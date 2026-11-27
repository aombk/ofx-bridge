use super::*;

fn round_trip(req: &Request, blobs: &[&[u8]]) -> Message<Request> {
    let mut buf = Vec::new();
    write_message(&mut buf, req, blobs).unwrap();
    read_message(&mut buf.as_slice()).unwrap()
}

#[test]
fn messages_round_trip_with_blobs() {
    let req = Request::Render(RenderRequest {
        instance: 7,
        time: 12.0,
        render_scale: [1.0, 1.0],
        window: [0, 0, 4, 2],
        params: BTreeMap::from([("gain".to_string(), ParamValue::Double(vec![1.5])), ("on".to_string(), ParamValue::Bool(true))]),
        keys: BTreeMap::from([("gain".to_string(), vec![0.0, 10.5])]),
        inputs: BTreeMap::from([("Source".to_string(), ImageDesc::packed([0, 0, 4, 2], ImageMemory::Blob { index: 0 }))]),
        other_frames: vec![TimedImage { clip: "Source".into(), time: 11.0, image: ImageDesc::packed([0, 0, 4, 2], ImageMemory::Blob { index: 2 }) }],
        output: ImageDesc::packed([0, 0, 4, 2], ImageMemory::Blob { index: 1 }),
        gpu: Some(GpuApi::Cuda),
        pixel_aspect: 4.0 / 3.0,
        colour: Some(RenderColour {
            clips: BTreeMap::from([("Source".to_string(), "lin_rec709_srgb".to_string())]),
            output: vec!["OfxColourspace_Source".into()],
        }),
        input_time: Some(5.5),
        status: Some(RenderStatus { interactive: false, sequential: true, draft: false }),
        time_changed: vec!["gain".into()],
    });
    let pixels = vec![3u8; 128];
    let msg = round_trip(&req, &[&pixels, &[], &pixels]);
    assert_eq!(msg.header, req);
    assert_eq!(msg.blobs, vec![pixels.clone(), Vec::new(), pixels]);
    // a render whose inputs are at its own time doesn't say so
    let Request::Render(r) = req else { unreachable!() };
    let json = serde_json::to_string(&RenderRequest { input_time: None, status: None, time_changed: vec![], ..r }).unwrap();
    assert!(!json.contains("inputTime"), "{json}");
    // nor a render that knows nothing of its status or of time changes (FilmCraft's renders)
    assert!(!json.contains("status") && !json.contains("timeChanged"), "{json}");
    let r: RenderRequest = serde_json::from_str(&json).unwrap();
    assert_eq!((r.status, r.time_changed.len()), (None, 0));
    assert_eq!(RenderStatus::default(), RenderStatus { interactive: true, sequential: false, draft: false });
}

#[test]
fn regions_and_pixel_aspects_round_trip() {
    let req = Request::Region(RegionRequest {
        instance: 3,
        time: 1.5,
        render_scale: [0.5, 0.5],
        pixel_aspect: 2.0,
        params: BTreeMap::new(),
        keys: BTreeMap::new(),
        inputs: BTreeMap::from([("Source".to_string(), [-4, -2, 64, 36])]),
    });
    assert_eq!(round_trip(&req, &[]).header, req);
    // square pixels aren't written, and an older request without them reads as square
    let json = serde_json::to_string(&RegionRequest {
        pixel_aspect: 1.0,
        ..match req {
            Request::Region(r) => r,
            _ => unreachable!(),
        }
    })
    .unwrap();
    assert!(!json.contains("pixelAspect"), "{json}");
    let back: RegionRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(back.pixel_aspect, 1.0);
    let resp = Response::Region { rod: Some([-10, -10, 74, 46]) };
    assert_eq!(serde_json::from_str::<Response>(&serde_json::to_string(&resp).unwrap()).unwrap(), resp);
    // hostile aspects become square
    for v in [f64::NAN, f64::INFINITY, 0.0, -1.0, 1e9, 1e-9] {
        assert_eq!(sane_pixel_aspect(v), 1.0, "{v}");
    }
    assert_eq!(sane_pixel_aspect(0.9), 0.9);
}

#[test]
fn param_values_keep_their_type() {
    for v in [ParamValue::Bool(false), ParamValue::Int(vec![2, 3]), ParamValue::Double(vec![0.5]), ParamValue::String("x".into())] {
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(serde_json::from_str::<ParamValue>(&json).unwrap(), v, "{json}");
    }
}

#[test]
fn closed_stream_is_closed_not_an_error() {
    assert!(matches!(read_message::<Request, _>(&mut [].as_slice()), Err(WireError::Closed)));
}

#[test]
fn hostile_lengths_are_rejected_without_allocating() {
    // A header length past the cap.
    let mut buf = (MAX_HEADER_BYTES + 1).to_le_bytes().to_vec();
    assert!(matches!(read_message::<Request, _>(&mut buf.as_slice()), Err(WireError::TooLarge(_))));
    // A header that claims more bytes than the stream has.
    buf = 1000u32.to_le_bytes().to_vec();
    buf.extend_from_slice(b"{}");
    assert!(read_message::<Request, _>(&mut buf.as_slice()).is_err());
    // A blob that claims a gigabyte and has 3 bytes.
    let mut good = Vec::new();
    write_message(&mut good, &Request::Shutdown, &[]).unwrap();
    let blob_count_at = good.len() - 4;
    good.truncate(blob_count_at);
    good.extend_from_slice(&1u32.to_le_bytes());
    good.extend_from_slice(&(MAX_BLOB_BYTES - 1).to_le_bytes());
    good.extend_from_slice(&[1, 2, 3]);
    assert!(read_message::<Request, _>(&mut good.as_slice()).is_err());
}

#[test]
fn truncated_messages_never_panic() {
    let req = Request::CreateInstance { plugin: "a.b".into(), context: "Filter".into(), project: ProjectInfo::default(), colour: None };
    let mut buf = Vec::new();
    write_message(&mut buf, &req, &[&[9u8; 40]]).unwrap();
    for cut in 0..buf.len() {
        let _ = read_message::<Request, _>(&mut &buf[..cut]);
    }
    for i in 0..buf.len() {
        let mut bad = buf.clone();
        bad[i] ^= 0x5a;
        let _ = read_message::<Request, _>(&mut bad.as_slice());
    }
}

#[test]
fn image_sizes_are_checked() {
    let img = ImageDesc::packed([0, 0, 1920, 1080], ImageMemory::Blob { index: 0 });
    assert_eq!(img.byte_len(), Some(1920 * 1080 * 16));
    let short = ImageDesc { row_bytes: 10, ..img.clone() };
    assert_eq!(short.byte_len(), None);
    let inverted = ImageDesc::packed([10, 10, 0, 0], ImageMemory::Blob { index: 0 });
    assert_eq!((inverted.width(), inverted.height(), inverted.byte_len()), (0, 0, Some(0)));
    let huge = ImageDesc { row_bytes: u64::MAX, ..img };
    assert_eq!(huge.byte_len(), None);
}

#[test]
fn gpu_choice_prefers_cuda_and_needs_both_sides() {
    let mut info = PluginInfo::default();
    info.gpu.insert(GpuApi::OpenCl, Support::Yes);
    info.gpu.insert(GpuApi::Cuda, Support::Yes);
    assert_eq!(info.pick_gpu(&[GpuApi::Cuda, GpuApi::OpenCl]), Some(GpuApi::Cuda));
    assert_eq!(info.pick_gpu(&[GpuApi::OpenCl]), Some(GpuApi::OpenCl));
    assert_eq!(info.pick_gpu(&[GpuApi::Metal]), None);
    info.gpu.insert(GpuApi::Metal, Support::No);
    assert_eq!(info.pick_gpu(&[GpuApi::Metal]), None);
    // OpenGL comes last, unless the plug-in needs it
    info.gpu.insert(GpuApi::OpenGl, Support::Yes);
    assert_eq!(info.pick_gpu(&[GpuApi::OpenGl, GpuApi::OpenCl]), Some(GpuApi::OpenCl));
    assert_eq!(info.pick_gpu(&[GpuApi::OpenGl]), Some(GpuApi::OpenGl));
    info.gpu.insert(GpuApi::OpenGl, Support::Needed);
    assert_eq!(info.pick_gpu(&[GpuApi::Cuda, GpuApi::OpenGl]), Some(GpuApi::OpenGl));
    assert_eq!(info.pick_gpu(&[GpuApi::Cuda]), Some(GpuApi::Cuda));
}

#[test]
fn overlay_pixels_pack_and_unpack() {
    // 4 × 3, two opaque pixels and one with only alpha
    let mut rgba = vec![0u8; 4 * 3 * 4];
    rgba[(4 + 1) * 4..(4 + 1) * 4 + 4].copy_from_slice(&[255, 0, 0, 255]);
    rgba[(4 + 2) * 4..(4 + 2) * 4 + 4].copy_from_slice(&[0, 9, 0, 9]);
    rgba[(2 * 4 + 3) * 4 + 3] = 1;
    let packed = pack_rgba(&rgba);
    assert!(packed.len() < rgba.len());
    assert_eq!(unpack_rgba(&packed, 4, 3).unwrap(), rgba);
    assert_eq!(opaque_bounds(&rgba, 4, 3), Some([1, 1, 4, 3]));
    assert_eq!(opaque_bounds(&[0; 48], 4, 3), None, "nothing drawn");
    assert_eq!(opaque_bounds(&[1; 8], 4, 3), None, "too short");
    assert!(pack_rgba(&[0; 64]).is_empty(), "transparent packs to nothing");
    assert_eq!(unpack_rgba(&[], 2, 2).unwrap(), vec![0; 16]);
}

#[test]
fn hostile_overlay_pixels_are_errors() {
    let packed = pack_rgba(&[7u8; 16]);
    for (w, h) in [(0, 1), (1, 0), (MAX_OVERLAY_SIDE + 1, 1), (MAX_OVERLAY_SIDE, MAX_OVERLAY_SIDE)] {
        assert!(unpack_rgba(&packed, w, h).is_err(), "{w} × {h}");
    }
    assert!(unpack_rgba(&packed, 1, 1).is_err(), "more pixels than the picture");
    let mut skip = Vec::new();
    skip.extend_from_slice(&u32::MAX.to_le_bytes());
    skip.extend_from_slice(&1u32.to_le_bytes());
    skip.extend_from_slice(&[1, 2, 3, 4]);
    assert!(unpack_rgba(&skip, 4, 4).is_err(), "a skip past the end");
    let mut huge = Vec::new();
    huge.extend_from_slice(&0u32.to_le_bytes());
    huge.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(unpack_rgba(&huge, 4, 4).is_err(), "a run past the end");
    for cut in 0..packed.len() {
        let _ = unpack_rgba(&packed[..cut], 4, 1);
    }
    assert!(unpack_rgba(&packed[..packed.len() - 1], 4, 1).is_err(), "cut short");
}

#[test]
fn hostile_gl_views_are_capped() {
    let v = GlView { rect: [0.0, 0.0, 100.0, 50.0], size: [1_000_000, 500_000] }.sanitised().unwrap();
    assert!(v.size[0] <= MAX_OVERLAY_SIDE && v.size[1] <= MAX_OVERLAY_SIDE);
    assert!(u64::from(v.size[0]) * u64::from(v.size[1]) <= MAX_OVERLAY_PIXELS);
    assert!((f64::from(v.size[0]) / f64::from(v.size[1]) - 2.0).abs() < 0.01, "scaled evenly: {:?}", v.size);
    let v = GlView { rect: [0.0, 0.0, 100.0, 50.0], size: [4096, 4096] }.sanitised().unwrap();
    assert!(u64::from(v.size[0]) * u64::from(v.size[1]) <= MAX_OVERLAY_PIXELS);
    assert_eq!(GlView { rect: [0.0, 0.0, 1.0, 1.0], size: [0, 0] }.sanitised().unwrap().size, [1, 1]);
    for rect in [[f64::NAN, 0.0, 1.0, 1.0], [0.0, 0.0, 0.0, 1.0], [5.0, 0.0, 1.0, 1.0], [0.0, 0.0, 1e300, 1.0]] {
        assert_eq!(GlView { rect, size: [10, 10] }.sanitised(), None, "{rect:?}");
    }
    assert_eq!(GlView { rect: [0.0, 0.0, 10.0, 10.0], size: [640, 480] }.sanitised().unwrap().size, [640, 480]);
}

#[test]
fn plugin_info_without_a_render_depth_still_parses() {
    let mut info = PluginInfo { identifier: "com.example.Old".into(), render_depth: "OfxBitDepthByte".into(), ..PluginInfo::default() };
    let json = serde_json::to_value(&info).unwrap();
    assert_eq!(json["renderDepth"], "OfxBitDepthByte");
    let mut old = json;
    old.as_object_mut().unwrap().remove("renderDepth");
    let parsed: PluginInfo = serde_json::from_value(old).unwrap();
    info.render_depth.clear();
    assert_eq!(parsed, info);
}

#[test]
fn gpu_images_round_trip() {
    let g = GpuHandle { id: 3, kind: GpuHandleKind::VulkanOpaqueWin32, handle: 0x1234, size: 1 << 20, offset: 64, dedicated: true };
    let img = ImageDesc::packed([0, 0, 8, 8], ImageMemory::Gpu(g));
    let json = serde_json::to_string(&img).unwrap();
    assert_eq!(serde_json::from_str::<ImageDesc>(&json).unwrap(), img, "{json}");
    for m in [ImageMemory::Blob { index: 2 }, ImageMemory::Shared { name: "x".into(), len: 9, offset: 1 }] {
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<ImageMemory>(&json).unwrap(), m, "{json}");
    }
}

#[test]
fn frame_requests_round_trip() {
    let mut buf = Vec::new();
    write_message(&mut buf, &Response::NeedFrame { clip: "Source".into(), time: 41.0 }, &[]).unwrap();
    let back: Message<Response> = read_message(&mut buf.as_slice()).unwrap();
    assert_eq!(back.header, Response::NeedFrame { clip: "Source".into(), time: 41.0 });
    for image in [None, Some(ImageDesc::packed([0, 0, 2, 2], ImageMemory::Shared { name: "fcofx1-2".into(), len: 64, offset: 0 }))] {
        let req = Request::Frame { image };
        assert_eq!(round_trip(&req, &[]).header, req);
    }
}

#[test]
fn hello_without_gpu_import_imports_nothing() {
    let hello = Response::Hello { protocol: 5, host: "h".into(), gpu: vec![GpuApi::Cuda, GpuApi::OpenCl], gpu_import: vec![GpuApi::Cuda] };
    let mut json = serde_json::to_value(&hello).unwrap();
    let back: Response = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back, hello);
    json.as_object_mut().unwrap().remove("gpu_import").expect("the field is sent");
    let old: Response = serde_json::from_value(json).unwrap();
    assert_eq!(old, Response::Hello { protocol: 5, host: "h".into(), gpu: vec![GpuApi::Cuda, GpuApi::OpenCl], gpu_import: Vec::new() });
}

#[test]
fn mid_request_parameter_messages_round_trip() {
    let ask = Response::NeedParams { times: vec![1.0, 2.5] };
    let mut buf = Vec::new();
    write_message(&mut buf, &ask, &[]).unwrap();
    assert_eq!(read_message::<Response, _>(&mut buf.as_slice()).unwrap().header, ask);
    let answer = Request::Params { values: vec![BTreeMap::from([("gain".to_string(), ParamValue::Double(vec![2.0]))]), BTreeMap::new()] };
    assert_eq!(round_trip(&answer, &[]).header, answer);
    let done = Response::Rendered {
        gpu: None,
        messages: vec![],
        persistent: None,
        changed: BTreeMap::from([("b".to_string(), ParamValue::Bool(true))]),
        state: BTreeMap::from([("scaleR".to_string(), ParamState { enabled: false, secret: false, ..ParamState::default() })]),
        keys: vec![KeyOp::Set { param: "gain".into(), time: 3.0, value: ParamValue::Double(vec![2.0]) }],
        output_colourspace: Some("srgb_tx".into()),
        preferred: BTreeMap::from([("Source".to_string(), vec!["ACEScg".to_string()])]),
        gpu_update: Some(GpuStatus { gpu: vec![GpuApi::OpenGl], gpu_import: vec![GpuApi::OpenGl] }),
    };
    buf.clear();
    write_message(&mut buf, &done, &[]).unwrap();
    assert_eq!(read_message::<Response, _>(&mut buf.as_slice()).unwrap().header, done);
}

#[test]
fn key_times_are_cleaned() {
    assert_eq!(clean_key_times(&[3.0, f64::NAN, 1.0, f64::INFINITY, 1.0 + 1e-12, -2.0]), vec![-2.0, 1.0, 3.0]);
    let many: Vec<f64> = (0..100_000).rev().map(f64::from).collect();
    let clean = clean_key_times(&many);
    assert_eq!(clean.len(), MAX_KEYS_PER_PARAM);
    assert!(clean.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn groups_pages_and_clip_labels_read_from_older_descriptions() {
    // Descriptions cached before groups said whether they open, pages listed their children and
    // clips had labels.
    assert_eq!(serde_json::from_str::<ParamKind>(r#"{"type":"group"}"#).unwrap(), ParamKind::Group { open: true });
    assert_eq!(serde_json::from_str::<ParamKind>(r#"{"type":"page"}"#).unwrap(), ParamKind::Page { children: Vec::new() });
    let clip: ClipInfo = serde_json::from_str(r#"{"name":"Mask","optional":true,"isMask":true,"temporalAccess":false,"components":[]}"#).unwrap();
    assert_eq!((clip.name.as_str(), clip.label.as_str()), ("Mask", ""));
    for kind in [ParamKind::Group { open: false }, ParamKind::Page { children: vec!["a".into(), "g".into()] }] {
        let json = serde_json::to_string(&kind).unwrap();
        assert_eq!(serde_json::from_str::<ParamKind>(&json).unwrap(), kind, "{json}");
    }
}

#[test]
fn curves_are_never_mistaken_for_other_values() {
    let values = [
        ParamValue::Curves { curves: vec![vec![[0.0, 0.0], [1.0, 1.0]], vec![]] },
        ParamValue::Curves { curves: vec![] },
        ParamValue::Curves { curves: vec![vec![]] },
        ParamValue::Int(vec![]),
        ParamValue::Double(vec![0.5, 1.0]),
    ];
    for v in values {
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(serde_json::from_str::<ParamValue>(&json).unwrap(), v, "{json}");
    }
    // curves travel as an object, so nested arrays alone are not a value
    assert!(serde_json::from_str::<ParamValue>("[[[0, 0]]]").is_err());
    assert_eq!(serde_json::to_value(ParamValue::Curves { curves: vec![vec![[0.0, 1.0]]] }).unwrap(), serde_json::json!({"curves": [[[0.0, 1.0]]]}));
}

#[test]
fn hostile_curves_are_capped_and_sorted() {
    let many: Vec<Vec<[f64; 2]>> = (0..500).map(|i| (0..5000).map(|j| [f64::from(5000 - j), f64::from(i)]).collect()).collect();
    let c = sanitise_curves(&many);
    assert_eq!(c.len(), MAX_CURVES);
    assert!(c.iter().all(|c| c.len() == MAX_CURVE_POINTS && c.windows(2).all(|w| w[0][0] <= w[1][0])));
    let bad = sanitise_curves(&[vec![[f64::NAN, 0.0], [0.5, f64::INFINITY], [0.25, 0.5]]]);
    assert_eq!(bad, vec![vec![[0.25, 0.5]]]);
}

#[test]
fn overlay_messages_round_trip() {
    for event in [
        OverlayEvent::Draw,
        OverlayEvent::PenDown { position: [1.0, 2.0], pressure: 1.0 },
        OverlayEvent::PenMotion { position: [3.0, 4.0], pressure: 0.5 },
        OverlayEvent::PenUp { position: [5.0, 6.0], pressure: 0.0 },
        OverlayEvent::KeyDown { sym: 0x61, text: "a".into() },
        OverlayEvent::KeyUp { sym: 0xff1b, text: String::new() },
    ] {
        let req = Request::Overlay(OverlayRequest {
            instance: 3,
            time: 2.0,
            params: BTreeMap::from([("p".to_string(), ParamValue::Curves { curves: vec![vec![[0.0, 0.0]]] })]),
            pixel_scale: [0.5, 0.5],
            event,
            keys: BTreeMap::from([("p".to_string(), vec![1.0])]),
            gl: Some(GlView { rect: [0.0, 0.0, 1920.0, 1080.0], size: [960, 540] }),
        });
        assert_eq!(round_trip(&req, &[]).header, req);
    }
    let drawing = Drawing {
        items: vec![DrawItem {
            primitive: Primitive::Text,
            points: vec![[1.0, 2.0]],
            colour: [1.0, 0.0, 0.0, 1.0],
            width: 2.0,
            stipple: Stipple::Dash,
            text: "hi".into(),
            align: 0x11,
        }],
        truncated: false,
    };
    let resp = Response::Overlay {
        handled: true,
        changed: BTreeMap::from([("point".to_string(), ParamValue::Double(vec![1.0, 2.0]))]),
        drawing: Some(drawing),
        messages: Vec::new(),
        keys: vec![KeyOp::DeleteAll { param: "point".into() }],
        image: Some(OverlayPixels { rect: [10.0, 20.0, 30.0, 40.0], width: 2, height: 2 }),
        gpu_update: None,
    };
    let mut buf = Vec::new();
    write_message(&mut buf, &resp, &[]).unwrap();
    assert_eq!(read_message::<Response, _>(&mut buf.as_slice()).unwrap().header, resp);
}

#[test]
fn hostile_drawings_are_capped() {
    let item = |n: usize| DrawItem {
        primitive: Primitive::LineStrip,
        points: (0..n).map(|i| [i as f64, 0.0]).collect(),
        colour: [f32::NAN, 2.0, -1.0, 1.0],
        width: f32::INFINITY,
        stipple: Stipple::Solid,
        text: "é".repeat(1000),
        align: 0,
    };
    let d = Drawing { items: (0..10_000).map(|_| item(100)).collect(), truncated: false }.sanitised();
    assert!(d.truncated);
    assert!(d.items.len() <= MAX_DRAW_ITEMS);
    assert!(d.items.iter().map(|i| i.points.len()).sum::<usize>() <= MAX_DRAW_POINTS);
    let first = &d.items[0];
    assert_eq!(first.colour, [1.0, 1.0, 0.0, 1.0]);
    assert_eq!(first.width, 0.0);
    assert!(first.text.len() <= MAX_DRAW_TEXT && first.text.chars().all(|c| c == 'é'));
    // a single huge item is cut, items without finite points go
    let mut nan = item(3);
    nan.points = vec![[f64::NAN, 0.0], [0.0, f64::INFINITY]];
    let d = Drawing { items: vec![nan, item(MAX_DRAW_POINTS * 3)], truncated: false }.sanitised();
    assert_eq!(d.items.len(), 1);
    assert_eq!(d.items[0].points.len(), MAX_DRAW_POINTS);
    assert!(d.truncated);
}

#[test]
fn old_descriptions_still_parse() {
    // caches written before overlays, parametric parameters and normalised defaults
    let json = serde_json::json!({"type": "double", "dim": 2, "default": [0.5, 0.5], "min": [], "max": [], "displayMin": [], "displayMax": [], "digits": 2, "doubleType": "OfxParamDoubleTypeXYAbsolute"});
    let k: ParamKind = serde_json::from_value(json).unwrap();
    assert!(matches!(k, ParamKind::Double { normalised_default: false, .. }));
    let mut info = serde_json::to_value(PluginInfo::default()).unwrap();
    info.as_object_mut().unwrap().remove("overlay");
    assert_eq!(serde_json::from_value::<PluginInfo>(info).unwrap().overlay, OverlayKind::None);
}

#[test]
fn messages_progress_and_questions_round_trip() {
    let resp = |r: &Response| {
        let mut buf = Vec::new();
        write_message(&mut buf, r, &[]).unwrap();
        read_message::<Response, _>(&mut buf.as_slice()).unwrap().header
    };
    for r in [
        Response::Ask { text: "Overwrite the profile?".into() },
        Response::Progress(ProgressEvent::Start { label: "Analysing".into() }),
        Response::Progress(ProgressEvent::Update { fraction: 0.25 }),
        Response::Progress(ProgressEvent::End),
        Response::InstanceCreated { instance: 3, time_domain: Some([0.0, 42.0]) },
        Response::ParamsChanged {
            values: BTreeMap::new(),
            state: BTreeMap::new(),
            messages: vec![PluginMessage::new(MessageKind::Warning, "careful")],
            persistent: Some(PluginMessage::new(MessageKind::Error, "no licence")),
            goto_time: Some(12.0),
            keys: vec![KeyOp::Delete { param: "gain".into(), time: 4.5 }],
        },
    ] {
        assert_eq!(resp(&r), r);
    }
    for r in [
        Request::Answer { yes: true },
        Request::ProgressReply { cancel: true },
        Request::PurgeCaches,
        Request::Edit { instance: 2, editing: false },
        Request::SyncPrivateData { instance: 1, time: 0.0, params: BTreeMap::new(), keys: BTreeMap::new() },
    ] {
        assert_eq!(round_trip(&r, &[]).header, r);
    }
    // an older helper's answers still read: no time domain, no messages
    let old: Response = serde_json::from_str(r#"{"op":"instanceCreated","instance":4}"#).unwrap();
    assert_eq!(old, Response::InstanceCreated { instance: 4, time_domain: None });
    let old: Response = serde_json::from_str(r#"{"op":"paramsChanged","values":{}}"#).unwrap();
    assert!(matches!(old, Response::ParamsChanged { messages, persistent: None, goto_time: None, .. } if messages.is_empty()));
    assert_eq!(MessageKind::from_ofx("OfxMessageQuestion"), MessageKind::Question);
    assert_eq!(MessageKind::from_ofx("OfxMessageLog"), MessageKind::Log);
    assert_eq!(MessageKind::from_ofx("whatever"), MessageKind::Message);
}

#[test]
fn hostile_messages_are_capped() {
    // a huge text is cut at a character boundary; control characters go
    let huge = "é".repeat(MAX_MESSAGE_TEXT * 4);
    let m = PluginMessage::new(MessageKind::Error, &huge);
    assert!(m.text.len() <= MAX_MESSAGE_TEXT && m.text.chars().all(|c| c == 'é'), "{}", m.text.len());
    assert_eq!(PluginMessage::new(MessageKind::Message, "  a\u{0}b\u{1b}[31m\nc\t ").text, "a b [31m\nc");
    // a flood keeps the first ones, and drops empty ones
    let flood: Vec<PluginMessage> =
        (0..10_000).map(|i| PluginMessage { kind: MessageKind::Message, text: if i == 0 { " ".into() } else { "x".repeat(i) } }).collect();
    let kept = sanitise_messages(flood);
    assert_eq!(kept.len(), MAX_MESSAGES - 1);
    assert!(kept.iter().all(|m| !m.text.is_empty() && m.text.len() <= MAX_MESSAGE_TEXT));
}

#[test]
fn live_labels_options_and_hints_are_capped() {
    let st = ParamState {
        enabled: true,
        secret: false,
        label: Some(format!("  New\u{0}label{}", "é".repeat(MAX_LABEL_TEXT))),
        hint: Some("line one\nline two\u{1b}".into()),
        options: Some((0..10_000).map(|i| if i == 0 { "x".repeat(MAX_OPTION_TEXT * 3) } else { format!("Option {i}") }).collect()),
    }
    .sanitised();
    let label = st.label.unwrap();
    assert!(label.starts_with("New label") && label.len() <= MAX_LABEL_TEXT, "{}", label.len());
    assert_eq!(st.hint.as_deref(), Some("line one\nline two"));
    let options = st.options.unwrap();
    assert_eq!(options.len(), MAX_CHOICE_OPTIONS);
    assert!(options[0].len() <= MAX_OPTION_TEXT && options[1] == "Option 1");
    // an older helper's state (enabled and secret only) still reads
    let old: ParamState = serde_json::from_str(r#"{"enabled":false,"secret":true}"#).unwrap();
    assert_eq!(old, ParamState { enabled: false, secret: true, label: None, hint: None, options: None });
}

#[test]
fn hostile_key_operations_are_dropped_or_capped() {
    let ops = vec![
        KeyOp::Set { param: "a".into(), time: f64::NAN, value: ParamValue::Double(vec![1.0]) },
        KeyOp::Delete { param: "a".into(), time: 1e12 },
        KeyOp::DeleteAll { param: String::new() },
        KeyOp::Set { param: "c".into(), time: 2.0, value: ParamValue::Curves { curves: vec![vec![[1.0, 1.0], [f64::NAN, 0.0], [0.0, 0.0]]] } },
        KeyOp::Delete { param: "x".repeat(5000), time: 1.0 },
    ];
    let kept = sanitise_key_ops(ops);
    assert_eq!(kept, vec![KeyOp::Set { param: "c".into(), time: 2.0, value: ParamValue::Curves { curves: vec![vec![[0.0, 0.0], [1.0, 1.0]]] } }]);
    let flood: Vec<KeyOp> = (0..100_000).map(|i| KeyOp::Delete { param: "p".into(), time: f64::from(i) }).collect();
    assert_eq!(sanitise_key_ops(flood).len(), MAX_KEY_OPS);
    for op in [
        KeyOp::Set { param: "p".into(), time: 1.5, value: ParamValue::Bool(true) },
        KeyOp::Delete { param: "p".into(), time: 0.0 },
        KeyOp::DeleteAll { param: "p".into() },
    ] {
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(serde_json::from_str::<KeyOp>(&json).unwrap(), op, "{json}");
    }
}

#[test]
fn parameter_interacts_strings_and_custom_parameters_describe_and_round_trip() {
    let req = Request::ParamInteract(ParamInteractRequest {
        instance: 3,
        param: "swatch".into(),
        time: 1.0,
        params: BTreeMap::new(),
        size: [200.0, 40.0],
        event: OverlayEvent::PenDown { position: [10.0, 5.0], pressure: 1.0 },
        keys: BTreeMap::new(),
    });
    assert_eq!(round_trip(&req, &[]).header, req);
    for event in [OverlayEvent::GainFocus, OverlayEvent::LoseFocus] {
        let r = Request::Overlay(OverlayRequest {
            instance: 1,
            time: 0.0,
            params: BTreeMap::new(),
            pixel_scale: [1.0, 1.0],
            event,
            keys: BTreeMap::new(),
            gl: None,
        });
        assert_eq!(round_trip(&r, &[]).header, r);
    }
    let info = InteractInfo { preferred: [f64::NAN, 1e9], minimum: [-5.0, 20.0], aspect: f64::INFINITY }.sanitised();
    assert_eq!(info, InteractInfo { preferred: [10.0, MAX_INTERACT_SIDE], minimum: [10.0, 20.0], aspect: 0.0 });
    let info = InteractInfo { preferred: [5.0, 5.0], minimum: [30.0, 12.0], aspect: 2.0 }.sanitised();
    assert_eq!((info.preferred, info.aspect), ([30.0, 12.0], 2.0), "never below the minimum");
    // descriptions cached before string flags, custom kinds and interacts still read
    let s: ParamKind = serde_json::from_str(r#"{"type":"string","default":"","mode":"OfxParamStringIsFilePath"}"#).unwrap();
    assert!(matches!(s, ParamKind::String { file_exists: true, .. }));
    let c: ParamKind = serde_json::from_str(r#"{"type":"custom","default":"abc"}"#).unwrap();
    assert_eq!(c, ParamKind::Custom { default: "abc".into(), interpolates: false });
    let p: ParamInfo = serde_json::from_str(
        r#"{"name":"n","label":"N","hint":"","parent":null,"animates":false,"secret":false,"enabled":true,"kind":{"type":"boolean","default":true}}"#,
    )
    .unwrap();
    assert_eq!(p.interact, None);
}

#[test]
fn colour_management_round_trips_and_hostile_names_are_dropped() {
    for style in [ColourStyle::None, ColourStyle::Basic, ColourStyle::Core, ColourStyle::Full, ColourStyle::Ocio] {
        assert_eq!(ColourStyle::from_ofx(style.ofx_name()), style);
        assert_eq!(serde_json::to_value(style).unwrap(), style.id());
    }
    assert_eq!(ColourStyle::from_ofx("OfxImageEffectColourManagementWhatever"), ColourStyle::None);
    assert!(ColourStyle::Basic < ColourStyle::Core && ColourStyle::Core < ColourStyle::Ocio);
    let req = Request::CreateInstance {
        plugin: "a.b".into(),
        context: "Filter".into(),
        project: ProjectInfo::default(),
        colour: Some(InstanceColour { style: ColourStyle::Core, config: NATIVE_CONFIG.into(), display: "srgb_display".into() }),
    };
    assert_eq!(round_trip(&req, &[]).header, req);
    let req = Request::Colour(ColourRequest { instance: 2, time: 3.0, params: BTreeMap::new(), keys: BTreeMap::new() });
    assert_eq!(round_trip(&req, &[]).header, req);
    let resp = Response::Colour { preferred: BTreeMap::from([("Source".to_string(), vec!["ACEScg".to_string(), "ofx_scene_linear".to_string()])]) };
    assert_eq!(serde_json::from_str::<Response>(&serde_json::to_string(&resp).unwrap()).unwrap(), resp);
    // older messages without colour read as before
    let info: PluginInfo =
        serde_json::from_str(&serde_json::to_string(&PluginInfo::default()).unwrap().replace(",\"colour\":{\"style\":\"none\"}", "")).unwrap();
    assert_eq!(info.colour, PluginColour::default());
    // hostile lists: empty, control characters, huge names, duplicates, too many
    let long = "x".repeat(MAX_COLOURSPACE_NAME + 1);
    let mut list = vec!["".to_string(), " ACEScg ".to_string(), "bad\u{0}name".to_string(), long.clone(), "ACEScg".to_string(), "lin_rec709".to_string()];
    list.extend((0..100_000).map(|i| format!("space{i}")));
    let clean = sanitise_colourspaces(&list);
    assert_eq!(clean.len(), MAX_COLOURSPACES);
    assert_eq!(&clean[..3], ["ACEScg", "lin_rec709", "space0"]);
    assert!(clean.iter().all(|s| s.len() <= MAX_COLOURSPACE_NAME));
    let map: BTreeMap<String, Vec<String>> =
        (0..1000).map(|i| (format!("clip{i}"), vec!["ACEScg".to_string()])).chain([(long, vec!["a".into()]), ("Empty".into(), vec![String::new()])]).collect();
    let clean = sanitise_preferred(map);
    assert_eq!(clean.len(), MAX_COLOUR_CLIPS);
    assert!(!clean.contains_key("Empty"));
}
