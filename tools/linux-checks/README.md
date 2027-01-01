# Checks on Linux

The scripts behind the Linux report in issue #1. They run `effectcraft-helper-ofx` over EffectCraft's
helper protocol, without EffectCraft and without a graphics card. The helper and the plug-ins run in a
sandbox (bubblewrap) with no network and no view of the home folder.

You need Python 3, a C compiler, bubblewrap, and the `include` folder of the
[OpenFX SDK](https://github.com/AcademySoftwareFoundation/openfx).

```sh
cargo build --release -p effectcraft-helper-ofx
tools/linux-checks/check.sh OPENFX/include target/release/effectcraft-helper-ofx
```

It takes a few seconds and writes only to `target/linux-checks`. **It prints what it got next to what is
right; it doesn't decide pass or fail.** With several helpers (before and after a change) it shows each one.

| File | What |
|---|---|
| `hostcheck.c`, `hostcheck.py` | A filter that shows what the host tells it: straight output, `IsIdentity` at another time, frames at other times, the clip's range, a crash while loading and while rendering (findings 1, 2, 3, 4, 5, 6) |
| `state.c`, `statecheck.py` | A filter that keeps state: a button's result after the clip's length changes, straight output switched on, a string choice (findings 2, 5a, 7) |
| `driver.py` | The protocol client. Run by itself, it renders every plug-in of [openfx-testbench](https://github.com/sandbranch/openfx-testbench) and compares with `ofxtesthost` and `ofxprobe` |

The two test plug-ins are written from the OpenFX headers only.
