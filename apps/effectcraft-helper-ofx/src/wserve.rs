//! A worker's side of the helper protocol: [`effectcraft_helper_host::serve`]'s requests and
//! answers, with the frame exchange file **mapped** instead of read and written.
//!
//! `serve` reads each frame out of the exchange file into a new buffer and writes the result back
//! (two copies of 33 MB at 1080p, through the file system: about 80 ms of a 120 ms GPU render).
//! Here the plug-in's frame is the file's own pages: the worker renders in place, and pictures
//! EffectCraft hands over for callbacks are read straight from the mapping. EffectCraft writes
//! the file with ordinary writes, which a mapping sees (Windows' cache manager and Unix's page
//! cache keep both views the same). The file grows as EffectCraft places pictures further in;
//! the mapping is made again, larger, when a picture lies past it (earlier mappings stay until
//! the request ends, as the frame may live in one).
//!
//! The worker serves the router only: it is never sent a nested render (the router passes those
//! to another worker), so a render arriving while it waits for an answer is refused.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::rc::Rc;
use std::sync::Arc;

use effectcraft_effects::plugin::{EffectPlugin, PluginFrame, PluginHost, PluginImage, PluginParams};
use effectcraft_helper_host::protocol::{ImageRef, MAX_LINE, PROTOCOL_VERSION, RemoteEffect, RenderRequest, Reply, Request, reply_line};
use effectcraft_helper_host::serve::Provider;
use ofx_core::shm::Mapping;

/// The frame exchange file, mapped.
struct Exchange {
    file: File,
    /// The current mapping (the whole file as it was), and older ones while a request may use them.
    maps: Vec<Rc<Mapping>>,
}

impl Exchange {
    fn open(path: &str) -> std::io::Result<Exchange> {
        Ok(Exchange { file: File::options().read(true).write(true).open(path)?, maps: Vec::new() })
    }

    /// The mapping holding the image at `at` and its byte range in it.
    fn region(&mut self, at: &ImageRef) -> Result<(Rc<Mapping>, std::ops::Range<usize>), String> {
        let bytes = at.bytes().ok_or_else(|| format!("image {}×{} is too large", at.width, at.height))?;
        let end = at.offset.checked_add(bytes).ok_or("image past the end of the file")?;
        let range = usize::try_from(at.offset).map_err(|_| "offset too large")?..usize::try_from(end).map_err(|_| "offset too large")?;
        if let Some(m) = self.maps.last()
            && m.len() as u64 >= end
        {
            return Ok((m.clone(), range));
        }
        let len = self.file.metadata().map_err(|e| format!("frame exchange: {e}"))?.len();
        if len < end {
            return Err(format!("frame exchange: the image at {}..{end} is past the file's end ({len})", at.offset));
        }
        let m = Rc::new(Mapping::file(&self.file, len)?);
        self.maps.push(m.clone());
        Ok((m, range))
    }

    /// Forgets mappings but the current one (between requests).
    fn settle(&mut self) {
        let n = self.maps.len();
        if n > 1 {
            self.maps.drain(..n - 1);
        }
    }

    fn read(&mut self, at: &ImageRef) -> Result<Vec<[f32; 4]>, String> {
        let (m, r) = self.region(at)?;
        let src = &m.bytes()[r];
        let mut out = vec![[0.0f32; 4]; src.len() / 16];
        bytemuck::cast_slice_mut::<[f32; 4], u8>(&mut out).copy_from_slice(src);
        Ok(out)
    }
}

pub fn serve_mapped(provider: &mut dyn Provider, input: impl BufRead, output: impl Write) -> Result<(), String> {
    let mut s = Server { provider, input: Box::new(input), output: Box::new(output), exchange: None, effects: HashMap::new(), rendering: false };
    loop {
        let Some(req) = s.next_request()? else { return Ok(()) };
        if matches!(req, Request::Shutdown) {
            return Ok(());
        }
        s.handle(req)?;
        if let Some(x) = s.exchange.as_mut() {
            x.settle();
        }
    }
}

struct Server<'p> {
    provider: &'p mut dyn Provider,
    input: Box<dyn BufRead + 'p>,
    output: Box<dyn Write + 'p>,
    exchange: Option<Exchange>,
    effects: HashMap<String, Arc<dyn EffectPlugin>>,
    rendering: bool,
}

impl Server<'_> {
    fn next_request(&mut self) -> Result<Option<Request>, String> {
        loop {
            let mut buf = vec![];
            let n = (&mut self.input).take(MAX_LINE).read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(None);
            }
            let line = String::from_utf8_lossy(&buf);
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Request>(line.trim()) {
                Ok(r) => return Ok(Some(r)),
                Err(e) => self.send(&Reply::Error { message: format!("bad request: {e}") })?,
            }
        }
    }

    fn send(&mut self, r: &Reply) -> Result<(), String> {
        let line = reply_line(r)?;
        self.output.write_all(line.as_bytes()).and_then(|_| self.output.flush()).map_err(|e| e.to_string())
    }

    fn describe(&mut self, list: Vec<Arc<dyn EffectPlugin>>, errors: Vec<String>) -> Result<(), String> {
        let mut effects = vec![];
        for e in list {
            let manifest = e.manifest().clone();
            effects.push(RemoteEffect { padding: self.provider.wants_padding(e.as_ref()), manifest: manifest.clone() });
            self.effects.insert(manifest.id, e);
        }
        self.send(&Reply::Effects { effects, errors })
    }

    fn handle(&mut self, req: Request) -> Result<(), String> {
        match req {
            Request::Hello { version, frames } => {
                if version != PROTOCOL_VERSION {
                    return self.send(&Reply::Error { message: format!("this helper speaks protocol {PROTOCOL_VERSION}, not {version}") });
                }
                match Exchange::open(&frames) {
                    Ok(x) => self.exchange = Some(x),
                    Err(e) => return self.send(&Reply::Error { message: format!("can't open the frame exchange file: {e}") }),
                }
                let (name, helper_version, loads) = (self.provider.name(), self.provider.version(), self.provider.loads());
                self.send(&Reply::Hello { version: PROTOCOL_VERSION, name, helper_version, loads })
            }
            Request::Describe => {
                let (list, errors) = self.provider.effects();
                self.describe(list, errors)
            }
            Request::Load { path } => match self.provider.load(&path) {
                Ok((list, errors)) => self.describe(list, errors),
                Err(message) => self.send(&Reply::Error { message }),
            },
            Request::Padding { effect, instance, time, scale, layer_size, flat, texts } => {
                let Some(e) = self.effects.get(&effect).cloned() else {
                    return self.send(&Reply::Error { message: format!("unknown effect `{effect}`") });
                };
                let params = PluginParams { manifest: e.manifest(), flat: &flat, texts: &texts };
                let pixels = e.padding(&params, time, scale, layer_size, instance);
                self.send(&Reply::Padding { pixels })
            }
            Request::Render(r) => {
                if self.rendering {
                    return self.send(&Reply::Error { message: "this OpenFX worker is busy with another render".into() });
                }
                self.rendering = true;
                let result = self.render(&r);
                self.rendering = false;
                match result {
                    Ok(()) => self.send(&Reply::Done),
                    Err(message) => self.send(&Reply::Error { message }),
                }
            }
            Request::Destroy { instance } => {
                self.provider.destroy(instance);
                Ok(())
            }
            Request::Ping => self.send(&Reply::Pong),
            Request::Image { .. } | Request::Params { .. } => self.send(&Reply::Error { message: "no callback is waiting for an answer".into() }),
            Request::Shutdown => Ok(()),
        }
    }

    fn render(&mut self, r: &RenderRequest) -> Result<(), String> {
        let e = self.effects.get(&r.effect).cloned().ok_or_else(|| format!("unknown effect `{}`", r.effect))?;
        let exchange = self.exchange.as_mut().ok_or("no frame exchange file (hello first)")?;
        let n = r.frame.pixels().ok_or("frame too large")?;
        let (map, range) = exchange.region(&r.frame)?;
        let params = PluginParams { manifest: e.manifest(), flat: &r.flat, texts: &r.texts };
        let bytes = &mut map.bytes()[range];
        // in place when the frame's offset suits f32s (EffectCraft's offsets do), else a copy
        let mut copy: Vec<[f32; 4]> = Vec::new();
        let in_place = bytemuck::try_cast_slice_mut::<u8, [f32; 4]>(bytes).is_ok();
        let pixels: &mut [[f32; 4]] = match bytemuck::try_cast_slice_mut::<u8, [f32; 4]>(bytes) {
            Ok(p) if p.len() == n => p,
            _ => {
                copy = vec![[0.0; 4]; n];
                bytemuck::cast_slice_mut::<[f32; 4], u8>(&mut copy).copy_from_slice(&map.bytes()[range_of(&r.frame)?]);
                &mut copy
            }
        };
        let mut frame = PluginFrame { width: r.frame.width, height: r.frame.height, pixels, scale: r.frame.scale, origin: r.frame.origin, layer_size: r.layer_size };
        let result = {
            let host = Callbacks { server: RefCell::new(&mut *self), req: r };
            e.render_v2(&mut frame, &params, r.time, &host)
        };
        result?;
        if !in_place {
            map.bytes()[range_of(&r.frame)?].copy_from_slice(bytemuck::cast_slice(&copy));
        }
        Ok(())
    }

    /// Asks EffectCraft something during a render and waits for the answer.
    fn ask(&mut self, q: &Reply) -> Result<Request, String> {
        self.send(q)?;
        loop {
            let req = self.next_request()?.ok_or("EffectCraft closed the pipe")?;
            match req {
                Request::Image { .. } | Request::Params { .. } => return Ok(req),
                Request::Shutdown => return Err("EffectCraft asked the helper to shut down".into()),
                other => self.handle(other)?,
            }
        }
    }

    fn image(&mut self, q: &Reply) -> Option<PluginImage> {
        let Ok(Request::Image { image: Some(at) }) = self.ask(q) else { return None };
        let pixels = self.exchange.as_mut()?.read(&at).ok()?;
        Some(PluginImage { width: at.width, height: at.height, pixels, origin: at.origin, scale: at.scale })
    }
}

fn range_of(at: &ImageRef) -> Result<std::ops::Range<usize>, String> {
    let start = usize::try_from(at.offset).map_err(|_| "offset too large")?;
    let len = usize::try_from(at.bytes().ok_or("image too large")?).map_err(|_| "image too large")?;
    Ok(start..start + len)
}

/// The plug-in's host during a render: questions go back to EffectCraft (through the router).
struct Callbacks<'a, 'p> {
    server: RefCell<&'a mut Server<'p>>,
    req: &'a RenderRequest,
}

impl PluginHost for Callbacks<'_, '_> {
    fn input_at(&self, layer_time: f64) -> Option<PluginImage> {
        self.server.try_borrow_mut().ok()?.image(&Reply::InputAt { time: layer_time })
    }
    fn layer_input(&self, param_id: &str, layer_time: f64) -> Option<PluginImage> {
        self.server.try_borrow_mut().ok()?.image(&Reply::LayerInput { param: param_id.to_string(), time: layer_time })
    }
    fn params_at(&self, layer_time: f64) -> Option<(Vec<f64>, Vec<String>)> {
        match self.server.try_borrow_mut().ok()?.ask(&Reply::ParamsAt { time: layer_time }) {
            Ok(Request::Params { values }) => values,
            _ => None,
        }
    }
    fn frame_rate(&self) -> f64 {
        self.req.frame_rate
    }
    fn time(&self) -> f64 {
        self.req.time
    }
    fn instance_key(&self) -> u64 {
        self.req.instance
    }
    fn frame_range(&self) -> Option<(f64, f64)> {
        self.req.frame_range
    }
}
