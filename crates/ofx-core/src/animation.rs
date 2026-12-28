//! Animated parameters inside the helper: values at other times, derivatives, integrals and
//! keyframes.
//!
//! FilmCraft sends each request the values at the request's time and the keyframe times of the
//! animated parameters. A plug-in asking for an animated parameter at another time
//! (`paramGetValueAtTime`, a derivative, an integral) makes the helper ask FilmCraft for its
//! values at those times ([`crate::frontend::ask_params`]), which are kept until the request ends.
//! Parameters without keyframes have one value at every time, so asking for them never leaves
//! the helper.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use ofx_protocol::{MAX_PARAM_TIMES, ParamValue};

use crate::objects::lock;

/// Most round trips to FilmCraft one request makes for parameter values; past it, plug-ins get
/// the request time's values.
const MAX_ASKS: u32 = 1024;
/// Most times whose values one request keeps.
const MAX_CACHED_TIMES: usize = 16384;
/// Half the step of a central-difference derivative, in frames.
const DERIVATIVE_STEP: f64 = 1.0 / 64.0;
/// Gauss–Legendre nodes and weights on [-1, 1] (8 points: exact for polynomials up to degree 15).
const GAUSS: [(f64, f64); 8] = [
    (-0.960_289_856_497_536_3, 0.101_228_536_290_376_3),
    (-0.796_666_477_413_626_7, 0.222_381_034_453_374_5),
    (-0.525_532_409_916_329, 0.313_706_645_877_887_3),
    (-0.183_434_642_495_649_8, 0.362_683_783_378_362),
    (0.183_434_642_495_649_8, 0.362_683_783_378_362),
    (0.525_532_409_916_329, 0.313_706_645_877_887_3),
    (0.796_666_477_413_626_7, 0.222_381_034_453_374_5),
    (0.960_289_856_497_536_3, 0.101_228_536_290_376_3),
];

/// The request in progress: its time and the values fetched at other times.
struct Request {
    time: f64,
    /// Values by time (`f64::to_bits`); an empty map for a time FilmCraft couldn't evaluate.
    values: HashMap<u64, BTreeMap<String, ParamValue>>,
    asks: u32,
}

static CURRENT: Mutex<Option<Request>> = Mutex::new(None);

/// Held by each test that makes requests: there is one at a time.
#[cfg(test)]
pub static ONE_REQUEST: Mutex<()> = Mutex::new(());

/// Values at other times can be asked for while this lives (one render or button press).
pub struct Scope;

/// Counts requests, so what was derived from one request's values isn't reused in the next.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Scope {
    pub fn begin(time: f64) -> Scope {
        GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *lock(&CURRENT) = Some(Request { time, values: HashMap::new(), asks: 0 });
        Scope
    }
}

/// The request in progress' number (changes with every [`Scope::begin`]).
pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

impl Drop for Scope {
    fn drop(&mut self) {
        *lock(&CURRENT) = None;
    }
}

/// The time of the request in progress (`None` outside one).
pub fn request_time() -> Option<f64> {
    lock(&CURRENT).as_ref().map(|r| r.time)
}

/// Whether `a` and `b` are the same time.
pub fn same_time(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

/// FilmCraft's values of parameter `name` at `times`, fetched with `ask` (FilmCraft, in the
/// helper) where they aren't known yet. `None` for a time that is the request's own (the
/// parameter's current value applies), isn't finite, or couldn't be fetched; all `None`
/// outside a request.
pub fn values_at(name: &str, times: &[f64], ask: &mut dyn FnMut(&[f64]) -> Option<Vec<BTreeMap<String, ParamValue>>>) -> Vec<Option<ParamValue>> {
    let mut guard = lock(&CURRENT);
    let Some(req) = guard.as_mut() else { return vec![None; times.len()] };
    let mut missing: Vec<f64> = Vec::new();
    for t in times {
        if t.is_finite() && !same_time(*t, req.time) && !req.values.contains_key(&t.to_bits()) && !missing.iter().any(|m| m.to_bits() == t.to_bits()) {
            missing.push(*t);
        }
    }
    for chunk in missing.chunks(MAX_PARAM_TIMES) {
        if req.asks >= MAX_ASKS {
            break;
        }
        req.asks = req.asks.saturating_add(1);
        if req.values.len().saturating_add(chunk.len()) > MAX_CACHED_TIMES {
            req.values.clear();
        }
        let answer = ask(chunk).unwrap_or_default();
        for (i, t) in chunk.iter().enumerate() {
            req.values.insert(t.to_bits(), answer.get(i).cloned().unwrap_or_default());
        }
    }
    times.iter().map(|t| req.values.get(&t.to_bits()).and_then(|m| m.get(name)).cloned()).collect()
}

/// The two times a derivative at `time` is taken between, and the distance between them.
pub fn derivative_times(time: f64) -> ([f64; 2], f64) {
    ([time - DERIVATIVE_STEP, time + DERIVATIVE_STEP], 2.0 * DERIVATIVE_STEP)
}

/// Quadrature for the integral of a parameter from `t1` to `t2` (OFX time): times to evaluate
/// it at, with weights. The range is split at the keyframes inside it; outside the keyframes
/// the value is constant (one node), between two keyframes an 8-point Gauss–Legendre rule
/// (exact for linear and hold segments, very close for curves). At most [`MAX_PARAM_TIMES`]
/// nodes: a range with more keyframes than that is split evenly instead. `None` for a range
/// that isn't finite.
pub fn integral_nodes(t1: f64, t2: f64, keys: &[f64]) -> Option<Vec<(f64, f64)>> {
    if !t1.is_finite() || !t2.is_finite() {
        return None;
    }
    let (lo, hi, sign) = if t1 <= t2 { (t1, t2, 1.0) } else { (t2, t1, -1.0) };
    if hi - lo <= 0.0 {
        return Some(Vec::new());
    }
    let (first, last) = (keys.first().copied().unwrap_or(f64::INFINITY), keys.last().copied().unwrap_or(f64::NEG_INFINITY));
    // breakpoints: the ends and the keyframes strictly inside
    let mut points = vec![lo];
    points.extend(keys.iter().copied().filter(|k| k.is_finite() && *k > lo && *k < hi));
    points.push(hi);
    let gauss_segments = points.windows(2).filter(|w| w[1] > first && w[0] < last).count();
    let mut nodes = Vec::new();
    let flat = |a: f64, b: f64| b <= first || a >= last;
    if gauss_segments.saturating_mul(GAUSS.len()).saturating_add(points.len()) > MAX_PARAM_TIMES {
        // too many keyframes in range: evenly spaced segments
        let n = MAX_PARAM_TIMES / GAUSS.len();
        let step = (hi - lo) / n as f64;
        points = (0..=n).map(|i| if i == n { hi } else { lo + step * i as f64 }).collect();
    }
    for w in points.windows(2) {
        let (a, b) = (w[0], w[1]);
        let len = b - a;
        if len <= 0.0 {
            continue;
        }
        if flat(a, b) {
            nodes.push(((a + b) * 0.5, sign * len));
        } else {
            let (mid, half) = ((a + b) * 0.5, len * 0.5);
            nodes.extend(GAUSS.iter().map(|(x, wt)| (mid + half * x, sign * half * wt)));
        }
    }
    Some(nodes)
}

/// `paramGetKeyIndex`: the keyframe at `time` (`direction` 0), the last one before it
/// (negative) or the first one after it (positive).
pub fn key_index(keys: &[f64], time: f64, direction: i32) -> Option<usize> {
    if !time.is_finite() {
        return None;
    }
    const EXACT: f64 = 1e-6;
    match direction {
        0 => keys.iter().position(|k| (k - time).abs() < EXACT),
        d if d < 0 => keys.iter().rposition(|k| *k < time - EXACT),
        _ => keys.iter().position(|k| *k > time + EXACT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn integrate(f: impl Fn(f64) -> f64, t1: f64, t2: f64, keys: &[f64]) -> f64 {
        integral_nodes(t1, t2, keys).unwrap().iter().map(|(t, w)| f(*t) * w).sum()
    }

    /// Linear from 1 at frame 0 to 3 at frame 10, constant outside.
    fn speed(t: f64) -> f64 {
        1.0 + 0.2 * t.clamp(0.0, 10.0)
    }

    #[test]
    fn integrals_are_exact_for_linear_and_hold_segments() {
        let keys = [0.0, 10.0];
        assert!((integrate(speed, 0.0, 10.0, &keys) - 20.0).abs() < 1e-9);
        assert!((integrate(speed, 0.0, 15.0, &keys) - 35.0).abs() < 1e-9);
        assert!((integrate(speed, -5.0, 5.0, &keys) - (5.0 + 7.5)).abs() < 1e-9);
        // reversed ranges are negative, empty ones zero
        assert!((integrate(speed, 10.0, 0.0, &keys) + 20.0).abs() < 1e-9);
        assert_eq!(integrate(speed, 3.0, 3.0, &keys), 0.0);
        // a hold (step at frame 4) is exact because the range is split at the keyframe
        let step = |t: f64| if t < 4.0 { 1.0 } else { 2.0 };
        assert!((integrate(step, 0.0, 10.0, &[0.0, 4.0, 10.0]) - 16.0).abs() < 1e-9);
        // a smooth curve between keyframes is close
        let curve = |t: f64| (t * 0.3).sin() + 2.0;
        let exact = (2.0 * 10.0) + (1.0 - (3.0f64).cos()) / 0.3;
        assert!((integrate(curve, 0.0, 10.0, &[0.0, 10.0]) - exact).abs() < 1e-9);
    }

    #[test]
    fn hostile_ranges_and_key_counts_stay_bounded() {
        assert!(integral_nodes(f64::NAN, 1.0, &[]).is_none());
        assert!(integral_nodes(0.0, f64::INFINITY, &[0.0]).is_none());
        // no keyframes: one node per side of nothing, the value is constant
        assert_eq!(integral_nodes(0.0, 1e300, &[]).unwrap().len(), 1);
        let many: Vec<f64> = (0..100_000).map(f64::from).collect();
        let nodes = integral_nodes(-1.0, 200_000.0, &many).unwrap();
        assert!(nodes.len() <= MAX_PARAM_TIMES, "{}", nodes.len());
        let total: f64 = nodes.iter().map(|(_, w)| w).sum();
        assert!((total - 200_001.0).abs() < 1e-6, "weights cover the range: {total}");
        let keys = [f64::NAN, 1.0];
        assert!(integral_nodes(0.0, 2.0, &keys).is_some());
    }

    #[test]
    fn key_indices_follow_ofx() {
        let keys = [0.0, 5.0, 10.0];
        assert_eq!(key_index(&keys, 5.0, 0), Some(1));
        assert_eq!(key_index(&keys, 4.0, 0), None);
        assert_eq!(key_index(&keys, 5.0, -1), Some(0));
        assert_eq!(key_index(&keys, 5.0, 1), Some(2));
        assert_eq!(key_index(&keys, 11.0, -1), Some(2));
        assert_eq!(key_index(&keys, 11.0, 1), None);
        assert_eq!(key_index(&keys, -1.0, -1), None);
        assert_eq!(key_index(&keys, f64::NAN, 0), None);
        assert_eq!(key_index(&[], 0.0, 1), None);
    }

    #[test]
    fn values_at_other_times_are_fetched_once_per_request() {
        let _one = lock(&ONE_REQUEST);
        let mut asked: Vec<Vec<f64>> = Vec::new();
        let mut ask = |times: &[f64]| -> Option<Vec<BTreeMap<String, ParamValue>>> {
            asked.push(times.to_vec());
            Some(times.iter().map(|t| BTreeMap::from([("speed".to_string(), ParamValue::Double(vec![*t * 2.0]))])).collect())
        };
        assert_eq!(values_at("speed", &[1.0], &mut ask), vec![None], "outside a request nothing is asked");
        {
            let _s = Scope::begin(5.0);
            let got = values_at("speed", &[1.0, 5.0, f64::NAN, 1.0, 2.0], &mut ask);
            let d = |v: f64| Some(ParamValue::Double(vec![v]));
            assert_eq!(got, vec![d(2.0), None, None, d(2.0), d(4.0)]);
            // cached: no second round trip
            assert_eq!(values_at("speed", &[2.0], &mut ask), vec![d(4.0)]);
            assert_eq!(values_at("other", &[2.0], &mut ask), vec![None]);
        }
        assert_eq!(asked, vec![vec![1.0, 2.0]]);
        assert!(lock(&CURRENT).is_none());
        // FilmCraft answering nothing: the current value applies
        let _s = Scope::begin(0.0);
        assert_eq!(values_at("speed", &[3.0], &mut |_| None), vec![None]);
        // a plug-in asking endlessly is cut off
        drop(_s);
        let _s = Scope::begin(0.0);
        let mut n = 0;
        for i in 0..(MAX_ASKS + 10) {
            values_at("speed", &[f64::from(i) + 0.5], &mut |t| {
                n += 1;
                Some(vec![BTreeMap::new(); t.len()])
            });
        }
        assert_eq!(n, MAX_ASKS);
    }
}
