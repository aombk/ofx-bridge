#!/usr/bin/env python3
"""Drives effectcraft-helper-ofx over EffectCraft's helper protocol (version 1), inside bubblewrap.

usage: driver.py --helper PROGRAM --bench OPENFX_TESTBENCH --out FOLDER [--only TEXT] [--no-compare]
Standard library only. Run by itself it goes through every plug-in of
https://github.com/sandbranch/openfx-testbench (run that once first: it downloads them and makes the
320x180 pictures) and compares with the reference hosts. See README.md.
"""
import argparse, array, json, math, os, select, shutil, struct, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor
from operator import sub

MAGIC = b"@ec-helper "
FPS = 24.0
W, H = 320, 180


def bwrap(binds, out, env=(), size="1073741824", shm=None):
    """The bench's sandbox (src/sandbox.rs): no network, no home, only /out writable."""
    a = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
         "--uid", "1000", "--gid", "1000", "--hostname", "testbench",
         "--setenv", "PATH", "/usr/bin", "--setenv", "HOME", "/tmp", "--setenv", "LANG", "C.UTF-8",
         "--setenv", "OMP_WAIT_POLICY", "passive"]
    for k, v in env:
        a += ["--setenv", k, v]
    a += ["--ro-bind", "/usr", "/usr"]
    for d in ["/bin", "/lib", "/lib64"]:
        a += ["--symlink", os.readlink(d), d] if os.path.islink(d) else ["--ro-bind-try", d, d]
    for p in ["/etc/ld.so.cache", "/etc/alternatives", "/etc/fonts"]:
        a += ["--ro-bind-try", p, p]
    a += ["--proc", "/proc", "--dev", "/dev", "--size", size, "--tmpfs", "/tmp"]
    a += ["--bind", shm, "/dev/shm"] if shm else ["--size", size, "--tmpfs", "/dev/shm"]
    for real, inside in binds:
        a += ["--ro-bind", real, inside]
    a += ["--bind", out, "/out", "--remount-ro", "/dev", "--remount-ro", "/", "--chdir", "/out", "--",
          "/usr/bin/prlimit", "--core=0", "--as=17179869184", "--fsize=1073741824"]
    return a


class HelperError(Exception):
    pass


class HelperGone(Exception):
    pass


class Helper:
    def __init__(self, program, plugins, out, env=(), timeout=60, shm=None):
        os.makedirs(out + "/state", exist_ok=True)
        json.dump({"folders": [], "standard_folder": False, "gpu": "cpu"}, open(out + "/state/ofx-helper.json", "w"))
        self.out, self.timeout, self.buf, self.asked = out, timeout, b"", []
        env = [("EFFECTCRAFT_HELPER_STATE_DIR", "/out/state"), ("OFX_PLUGIN_PATH", "/plugins"),
               ("OFX_GPU", "cpu"), ("EFFECTCRAFT_OFX_RENDER_MODE", "final"), *env]
        self.frames = open(out + "/frames", "w+b")
        self.err = open(out + "/stderr", "ab")
        self.p = subprocess.Popen(bwrap([(program, "/helper"), (plugins, "/plugins")], out, env, shm=shm)
                                  + ["/helper", "--effectcraft-helper"],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.err)
        self.hello = self.ask({"op": "hello", "version": 1, "frames": "/out/frames"})
        os.unlink(out + "/frames")  # as EffectCraft does on Unix

    def send(self, o):
        try:
            self.p.stdin.write(json.dumps(o).encode() + b"\n")
            self.p.stdin.flush()
        except OSError as e:
            raise HelperGone(f"stdin: {e}")

    def reply(self):
        end = time.monotonic() + self.timeout
        while True:
            line, nl, rest = self.buf.partition(b"\n")
            if nl:
                self.buf = rest
                if MAGIC in line:
                    return json.loads(line.split(MAGIC, 1)[1])
                continue
            if not select.select([self.p.stdout], [], [], max(0, end - time.monotonic()))[0]:
                raise HelperGone("no answer in time")
            got = os.read(self.p.stdout.fileno(), 1 << 20)
            if not got:
                raise HelperGone(f"exited ({self.p.wait()})")
            self.buf += got

    def ask(self, o):
        self.send(o)
        return self.reply()

    def put(self, offset, data):
        self.frames.seek(offset)
        self.frames.write(data)
        self.frames.flush()

    def render(self, effect, flat, texts, frame, still=None, clip=None, second=None, pad=0,
               instance=1, w=W, h=H, scale=1.0, layer=None, frame_range=(0, 0.5), at_none=False):
        """clip(n) and second(n) give the layer and the second input at frame n as RGBA bytes."""
        t = frame / FPS
        src = clip(frame)
        fw, fh = w + 2 * pad, h + 2 * pad
        if pad:
            row = w * 16
            src = b"".join([bytes(fw * 16 * pad)] + [bytes(16 * pad) + src[y * row:(y + 1) * row] + bytes(16 * pad)
                                                     for y in range(h)] + [bytes(fw * 16 * pad)])
        self.put(0, src)
        ref = {"offset": 0, "width": fw, "height": fh, "origin": [pad, pad], "scale": scale}
        self.asked = []
        nxt = len(src)
        r = self.ask({"op": "render", "effect": effect, "instance": instance, "time": t, "frame": ref,
                      "layer_size": layer or [w, h], "flat": flat, "texts": texts, "frame_rate": FPS,
                      "frame_range": list(frame_range) if frame_range else None})
        while r["op"] in ("input_at", "layer_input", "params_at"):
            self.asked.append((r["op"], round(r["time"] * FPS, 4)))
            if r["op"] == "params_at":
                r = self.ask({"op": "params", "values": [flat, texts]})
                continue
            get = clip if r["op"] == "input_at" else second
            n = round(r["time"] * FPS)
            if get is None or at_none:
                r = self.ask({"op": "image", "image": None})
                continue
            data = get(n)
            self.put(nxt, data)
            at = {"offset": nxt, "width": w, "height": h, "origin": [0, 0], "scale": scale}
            nxt += len(data)
            r = self.ask({"op": "image", "image": at})
        if r["op"] == "error":
            raise HelperError(r["message"])
        if r["op"] != "done":
            raise HelperGone(f"unexpected {r}")
        self.frames.seek(0)
        return self.frames.read(fw * fh * 16)

    def close(self):
        """Exit code and seconds after `shutdown`."""
        t = time.monotonic()
        try:
            self.send({"op": "shutdown"})
            self.p.stdin.close()
            code = self.p.wait(15)
        except (HelperGone, subprocess.TimeoutExpired, OSError):
            self.p.kill()
            code = self.p.wait()
            code = f"killed ({code})"
        self.p.stdout.close()
        self.frames.close()
        self.err.close()
        return code, round(time.monotonic() - t, 2)


# Pictures: RGBA f32 bytes, top row first.
def ppm(path):
    d = open(path, "rb").read()
    f = d.split(None, 4)
    w, h = int(f[1]), int(f[2])
    px = d[len(d) - w * h * 3:]
    lut = [struct.pack("<f", v / 255) for v in range(256)]
    one = struct.pack("<f", 1.0)
    return w, h, b"".join(lut[px[i]] + lut[px[i + 1]] + lut[px[i + 2]] + one for i in range(0, len(px), 3))


def pfm(path):
    d = open(path, "rb").read()
    f = d.split(None, 4)
    w, h = int(f[1]), int(f[2])
    px = d[len(d) - w * h * 12:]
    rows = [px[y * w * 12:(y + 1) * w * 12] for y in range(h - 1, -1, -1)]
    return w, h, b"".join(rows)


def rgb(rgba):
    a = array.array("f", rgba)
    out = array.array("f", bytes(len(a) // 4 * 12))
    for c in range(3):
        out[c::3] = a[c::4]
    return out


def floats(b):
    return b if isinstance(b, array.array) else array.array("f", b)


def diff(a, b, clamp=False):
    """Largest difference, and the share of values more than half an 8-bit step apart."""
    a, b = floats(a), floats(b)
    if len(a) != len(b):
        return math.inf, 1.0
    if a.tobytes() == b.tobytes():
        return 0.0, 0.0
    if clamp:
        a = [min(1.0, max(0.0, v)) if v == v else 0.0 for v in a]
        b = [min(1.0, max(0.0, v)) if v == v else 0.0 for v in b]
    d = [abs(x) if x == x else math.inf for x in map(sub, a, b)]
    # (a hair over half a step in float, a step and a half against ofxprobe's 8-bit files)
    lim = (1.5 if clamp else 0.5) / 255
    return max(d), sum(x > lim for x in d) / len(d)


def checks(px):
    a = floats(px)
    bad = sum(not math.isfinite(v) for v in a)
    alpha = a[3::4]
    note = []
    if bad:
        note.append(f"{bad} values not finite")
    if not any(rgb(px)):
        note.append("colors all 0")
    if not any(alpha):
        note.append("alpha all 0")
    elif min(alpha) < 0.999 or max(alpha) > 1.001:
        note.append(f"alpha {min(alpha):.3g} to {max(alpha):.3g}")
    return note


def defaults(m, w=W, h=H):
    flat, texts, at = [], [], {}
    for p in m["params"]:
        k, d = p["type"], p.get("default")
        if k in ("text", "hidden"):
            texts.append(d or "")
            continue
        v = {"slider": lambda: [d], "angle": lambda: [d], "checkbox": lambda: [float(d)], "popup": lambda: [float(d)],
             "point": lambda: [d[0] * w, d[1] * h], "point3": lambda: list(d), "color": lambda: list(d),
             "layer": lambda: [-1.0]}[k]()
        at[p["id"]] = len(flat)
        flat += [float(x) for x in v]
    return flat, texts, at


def others(m):
    """(id, other value) for parameters with one number."""
    for p in m["params"]:
        k, d = p["type"], p.get("default")
        if "toggle to press" in p["name"] or p["id"].startswith("retime_"):
            continue
        if k == "checkbox":
            yield p["id"], float(not d)
        elif k == "popup" and len(p["options"]) > 1:
            yield p["id"], float((d + 1) % len(p["options"]))
        elif k == "slider":
            lo, hi = p.get("sliderMin"), p.get("sliderMax")
            v = hi if hi - d >= d - lo else lo
            if p["integer"]:
                v = float(round(v))
            if v != d:
                yield p["id"], v


class Reference:
    def __init__(self, bench, out):
        t = bench + "/work/tools/"
        self.kit = t + [d for d in os.listdir(t) if d.startswith("test-kit") and os.path.isdir(t + d)][0]
        self.kit += "/openfx-test-kit-linux-x86_64"
        self.probe = t + [d for d in os.listdir(t) if d.startswith("ofxprobe") and os.path.isdir(t + d)][0]
        self.pics, self.out = bench + "/work/pictures", out

    def run(self, host, bundle, args, tag):
        out = f"{self.out}/{tag}"
        shutil.rmtree(out, ignore_errors=True)
        os.makedirs(out)
        prog, d = ("/host/bin/ofxtesthost", self.kit) if host == "testhost" else ("/host/ofxprobe", self.probe)
        cmd = bwrap([(d, "/host"), (self.pics, "/in"), (bundle, "/plugin/" + os.path.basename(bundle))], out)
        with open(out + "/log", "w") as log:
            try:
                r = subprocess.run(cmd + [prog, *args], stdin=subprocess.DEVNULL, stdout=log, stderr=log, timeout=60)
                return out, r.returncode
            except subprocess.TimeoutExpired:
                return out, "timeout"

    def still(self, ident, context, bundle, params, tag, frames=None):
        a = ["--verbose", "--plugin", ident, "--context", context.lower()]
        for k, v in params:
            a += ["--param", f"{k}={v:g}"]
        a += ["--depth", "Float", "--in", "/in/a0003.ppm", "--time", "3", "--out", "/out/f.pfm", "/plugin/" + os.path.basename(bundle)]
        out, code = self.run("testhost", bundle, a, tag)
        return pfm(out + "/f.pfm") if os.path.exists(out + "/f.pfm") else code

    def moving(self, ident, context, bundle, tag):
        a = ["--no-system-dirs", "--dir", "/plugin/" + os.path.basename(bundle), "--context", context.lower(),
             "--temporal", "1", "--frame-rate", "24", "--render", ident, "--depth", "float", "--identity"]
        if context == "Transition":
            a += ["--seq-from", "/in/a%04d.ppm", "--seq-to", "/in/b%04d.ppm", "--transition", "0.5"]
        elif context == "Generator":
            a += ["--size", f"{W}x{H}"]
        else:
            a += ["--seq", "/in/c%04d.ppm"]
        a += ["--batch", "/in/batch-3-7.txt"]
        out, code = self.run("probe", bundle, a, tag)
        got = []
        for n in range(3, 8):
            f = f"{out}/f{n:04}.ppm"
            got.append(ppm(f) if os.path.exists(f) else code)
        return got


def main():
    ap = argparse.ArgumentParser()
    for a in ("--helper", "--bench", "--out"):
        ap.add_argument(a, required=True)
    ap.add_argument("--only", default="")
    ap.add_argument("--no-compare", action="store_true")
    o = ap.parse_args()
    bench, out = os.path.abspath(o.bench), os.path.abspath(o.out)
    os.makedirs(out, exist_ok=True)
    pics = {v: [ppm(f"{bench}/work/pictures/{v}{n:04}.ppm")[2] for n in range(12)] for v in "abc"}
    at = lambda v: (lambda n: pics[v][min(11, max(0, n))])
    still = lambda n: pics["a"][3]
    root = bench + "/work/plugins"
    ref = Reference(bench, out + "/ref")
    results = []
    for pack in sorted(os.listdir(root)):
        if not os.path.isdir(f"{root}/{pack}") or o.only not in pack:
            continue
        name = pack.rsplit("-", 1)[0]
        hout = f"{out}/helper-{name}"
        shutil.rmtree(hout, ignore_errors=True)
        os.makedirs(hout)
        t0 = time.monotonic()
        h = Helper(os.path.abspath(o.helper), f"{root}/{pack}", hout)
        listing = h.ask({"op": "describe"})
        seconds = time.monotonic() - t0
        info = {}
        for b, e in json.load(open(hout + "/state/ofx-descriptions.json"))["binaries"].items():
            for p in e["description"]["plugins"]:
                info[(p["identifier"], p["context"])] = b
            for s in e["description"]["skipped"]:
                print("  skipped:", os.path.basename(b), s)
        print(f"== {name}: {len(listing['effects'])} effects described in {seconds:.1f} s; errors {listing['errors']}", flush=True)
        jobs, pool = [], ThreadPoolExecutor(4)
        for num, e in enumerate(listing["effects"]):
            m = e["manifest"]
            clean = lambda i: "ofx." + "".join(c if c.isascii() and (c.isalnum() or c in "._-") else "_" for c in i)
            ident = next(i for i, _ in info if m["id"] in (clean(i), clean(i) + ".transition", clean(i) + ".retimer"))
            ctxs = [c for i, c in info if i == ident]
            ctx = next((c for c in ctxs if (c == "Transition") == m["name"].endswith("(Transition)")
                        and (c == "Retimer") == m["name"].endswith("(Retimer)")), ctxs[0])
            real = f"{root}/{pack}" + info[(ident, ctx)][len("/plugins"):]
            bundle = os.path.dirname(os.path.dirname(os.path.dirname(real)))
            flat, texts, idx = defaults(m)
            r = {"package": name, "effect": m["id"], "context": ctx, "params": len(m["params"]), "notes": []}
            results.append(r)
            note = r["notes"].append
            second = at("b") if ctx == "Transition" else None
            if "Transition" in idx:
                flat[idx["Transition"]] = 0.5
            if ctx == "Transition":
                flat[idx["transition_to"]] = 2.0
            base, inst = None, num * 10 + 1

            def render(frame, fl=flat, **k):
                k = {"clip": still, "second": second, "instance": inst, **k}
                return h.render(m["id"], fl, texts, frame, **k)
            try:
                r["pad"] = h.ask({"op": "padding", "effect": m["id"], "instance": inst, "time": 3 / FPS, "scale": 1.0,
                                  "layer_size": [W, H], "flat": flat, "texts": texts})["pixels"] if e["padding"] else None
                base = render(3)
                r["asked"] = h.asked
                for c in checks(base):
                    note("default: " + c)
                r["repeat"] = render(3) == base
                r["changes_input"] = diff(base, pics["a"][3])[0] > 0.5 / 255
                r["param"] = None
                for n, (pid, v) in enumerate(others(m)):
                    if n >= 40:
                        break
                    fl = list(flat)
                    fl[idx[pid]] = v
                    try:
                        got = render(3, fl, instance=inst + 1)
                    except HelperError as x:
                        note(f"{pid}={v:g}: {x}")
                        continue
                    if diff(got, base)[0] > 0.5 / 255:
                        r["param"] = [pid, v]
                        break
                back = render(3, instance=inst + 1)
                r["back"] = back == base
                if r["pad"]:
                    p = r["pad"]
                    big = render(3, pad=p, instance=inst + 2)
                    fw = W + 2 * p
                    crop = b"".join(big[((y + p) * fw + p) * 16:((y + p) * fw + p + W) * 16] for y in range(H))
                    r["padded_diff"] = diff(crop, base)[0]
                move = at("a" if ctx == "Transition" else "c")
                seq = []
                for f in range(3, 8):
                    seq.append(render(f, clip=move, instance=inst + 3))
                    if f == 5:
                        r["asked_moving"] = h.asked
                for f, s in zip(range(3, 8), seq):
                    for c in checks(s):
                        note(f"frame {f}: " + c)
                h.send({"op": "destroy", "instance": inst + 3})
                r["again"] = render(5, clip=move, instance=inst + 4) == seq[2]
                if not o.no_compare:
                    def compare(r=r, base=base, got=got if r["param"] else None, seq=seq, ident=ident, ctx=ctx, bundle=bundle, num=num):
                        if ctx in ("Filter", "General"):
                            a = ref.still(ident, ctx, bundle, [], f"{name}-{num}-d")
                            r["testhost"] = diff(rgb(base), a[2]) if isinstance(a, tuple) else f"exit {a}"
                            if got:
                                a = ref.still(ident, ctx, bundle, [r["param"]], f"{name}-{num}-p")
                                r["testhost_param"] = diff(rgb(got), a[2]) if isinstance(a, tuple) else f"exit {a}"
                        a = ref.moving(ident, ctx, bundle, f"{name}-{num}-m")
                        r["probe"] = [diff(rgb(s), rgb(x[2]), clamp=True) if isinstance(x, tuple) else f"exit {x}" for s, x in zip(seq, a)]
                    jobs.append(pool.submit(compare))
            except HelperError as x:
                note(f"ERROR {x}")
            except HelperGone as x:
                note(f"HELPER GONE {x}")
                break
        for j in jobs:
            j.result()
        code, secs = h.close()
        print(f"   exit {code} after {secs} s")
        for r in results:
            if r["package"] == name:
                r["exit"] = code
                show = {k: v for k, v in r.items() if k not in ("package", "exit")}
                def nice(v):
                    return f"{v[0]:.4f}/{v[1] * 100:.1f}%" if isinstance(v, tuple) else str(v)
                for k in ("testhost", "testhost_param"):
                    if k in show:
                        show[k] = nice(show[k])
                if "probe" in show:
                    show["probe"] = [nice(v) for v in show["probe"]]
                print("  ", json.dumps(show), flush=True)
    json.dump(results, open(out + "/results.json", "w"), indent=1)


if __name__ == "__main__":
    main()
