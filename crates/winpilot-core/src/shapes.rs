//! Strokes for `draw`, given as points or as shapes that are turned into points.
//!
//! Units are pixels of the window's latest screenshot. Shapes save the model from writing out
//! dozens of points per curve.

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

/// Distance between generated points, in screenshot pixels.
const STEP: f64 = 6.0;
const MAX_POINTS: usize = 2000;

/// Turns one stroke into points: `[[x, y], ...]`, or an object with one of `circle: [cx, cy, r]`,
/// `ellipse: [cx, cy, rx, ry]`, `arc: [cx, cy, r, from, to]` (degrees, 0 = right, 90 = up), or
/// `curve: [[x, y], ...]` (a smooth line through the points; `"closed": true` joins the ends).
pub fn expand(v: &Value) -> Result<Vec<(f64, f64)>> {
    let pts = match v {
        Value::Array(_) => points(v, "a stroke")?,
        Value::Object(o) => {
            let keys: Vec<&str> = o.keys().map(String::as_str).filter(|k| *k != "closed").collect();
            match keys.as_slice() {
                ["circle"] => {
                    let [cx, cy, r] = nums::<3>(&o["circle"], "circle", "[cx, cy, r]")?;
                    arc(cx, cy, r, r, 0.0, 360.0)
                }
                ["ellipse"] => {
                    let [cx, cy, rx, ry] = nums::<4>(&o["ellipse"], "ellipse", "[cx, cy, rx, ry]")?;
                    arc(cx, cy, rx, ry, 0.0, 360.0)
                }
                ["arc"] => {
                    let [cx, cy, r, from, to] = nums::<5>(&o["arc"], "arc", "[cx, cy, r, from_degrees, to_degrees]")?;
                    arc(cx, cy, r, r, from, to)
                }
                ["curve"] => {
                    let p = points(&o["curve"], "curve")?;
                    curve(&p, o.get("closed").and_then(Value::as_bool).unwrap_or(false))
                }
                _ => bail!(
                    "a stroke is [[x, y], ...] or one of {{\"circle\": [cx, cy, r]}}, {{\"ellipse\": [cx, cy, rx, ry]}}, \
                     {{\"arc\": [cx, cy, r, from, to]}}, {{\"curve\": [[x, y], ...]}}"
                ),
            }
        }
        _ => bail!("a stroke must be a list of [x, y] points or a shape object"),
    };
    if pts.len() < 2 {
        bail!("a stroke needs at least 2 points");
    }
    if pts.len() > MAX_POINTS {
        bail!("a stroke has {} points; at most {MAX_POINTS} (split it, or use a smaller shape)", pts.len());
    }
    Ok(pts)
}

fn points(v: &Value, what: &str) -> Result<Vec<(f64, f64)>> {
    let arr = v.as_array().ok_or_else(|| anyhow!("{what} must be [[x, y], [x, y], ...]"))?;
    arr.iter()
        .map(|p| match p.as_array().map(|a| a.iter().map(Value::as_f64).collect::<Vec<_>>()).as_deref() {
            Some([Some(x), Some(y)]) if x.is_finite() && y.is_finite() => Ok((*x, *y)),
            _ => Err(anyhow!("each point in {what} must be [x, y] with two numbers")),
        })
        .collect()
}

fn nums<const N: usize>(v: &Value, what: &str, form: &str) -> Result<[f64; N]> {
    let arr = v.as_array().filter(|a| a.len() == N).ok_or_else(|| anyhow!("{what} must be {form}"))?;
    let mut out = [0.0; N];
    for (o, x) in out.iter_mut().zip(arr) {
        *o = x.as_f64().filter(|f| f.is_finite()).ok_or_else(|| anyhow!("{what} must be {form}, all numbers"))?;
    }
    Ok(out)
}

/// Points along an ellipse arc; angles in degrees, 0 = right, 90 = up (screen y grows downward).
fn arc(cx: f64, cy: f64, rx: f64, ry: f64, from: f64, to: f64) -> Vec<(f64, f64)> {
    let sweep = (to - from).to_radians();
    let len = sweep.abs() * rx.abs().max(ry.abs());
    let n = ((len / STEP).ceil() as usize).clamp(8, MAX_POINTS - 1);
    (0..=n)
        .map(|i| {
            let a = from.to_radians() + sweep * i as f64 / n as f64;
            (cx + rx * a.cos(), cy - ry * a.sin())
        })
        .collect()
}

/// A Catmull-Rom spline through the points.
fn curve(p: &[(f64, f64)], closed: bool) -> Vec<(f64, f64)> {
    if p.len() < 3 {
        return p.to_vec();
    }
    let n = p.len();
    let at = |i: isize| -> (f64, f64) {
        if closed {
            p[i.rem_euclid(n as isize) as usize]
        } else {
            p[i.clamp(0, n as isize - 1) as usize]
        }
    };
    let segs = if closed { n } else { n - 1 };
    let mut out = vec![p[0]];
    for s in 0..segs as isize {
        let (p0, p1, p2, p3) = (at(s - 1), at(s), at(s + 1), at(s + 2));
        let len = ((p2.0 - p1.0).powi(2) + (p2.1 - p1.1).powi(2)).sqrt();
        let k = ((len / STEP).ceil() as usize).max(1);
        for j in 1..=k {
            let t = j as f64 / k as f64;
            let (t2, t3) = (t * t, t * t * t);
            let f = |a: f64, b: f64, c: f64, d: f64| {
                0.5 * (2.0 * b + (c - a) * t + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2 + (3.0 * b - a - 3.0 * c + d) * t3)
            };
            out.push((f(p0.0, p1.0, p2.0, p3.0), f(p0.1, p1.1, p2.1, p3.1)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn circle_closes_and_keeps_its_radius() {
        let p = expand(&json!({"circle": [100, 50, 20]})).unwrap();
        let (a, b) = (p[0], p[p.len() - 1]);
        assert!((a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6);
        assert!(p.iter().all(|(x, y)| (((x - 100.0).powi(2) + (y - 50.0).powi(2)).sqrt() - 20.0).abs() < 1e-6));
        assert!(p.len() > 20);
    }

    #[test]
    fn arc_goes_up_at_90_degrees() {
        let p = expand(&json!({"arc": [0, 0, 10, 0, 90]})).unwrap();
        assert!((p[0].0 - 10.0).abs() < 1e-9);
        let end = p[p.len() - 1];
        assert!(end.0.abs() < 1e-9 && (end.1 + 10.0).abs() < 1e-9, "end {end:?}");
    }

    #[test]
    fn curve_passes_through_its_points() {
        let pts = json!([[0, 0], [40, 30], [80, 0]]);
        let p = expand(&json!({"curve": pts})).unwrap();
        assert!(p.iter().any(|(x, y)| (x - 40.0).abs() < 1e-9 && (y - 30.0).abs() < 1e-9));
        assert_eq!(p[p.len() - 1], (80.0, 0.0));
        let closed = expand(&json!({"curve": [[0, 0], [40, 30], [80, 0]], "closed": true})).unwrap();
        assert_eq!(closed[closed.len() - 1], (0.0, 0.0));
    }

    #[test]
    fn bad_strokes_are_explained() {
        assert!(expand(&json!({"square": [1, 2]})).unwrap_err().to_string().contains("circle"));
        assert!(expand(&json!({"circle": [1, 2]})).unwrap_err().to_string().contains("[cx, cy, r]"));
        assert!(expand(&json!([[1, 2]])).unwrap_err().to_string().contains("at least 2"));
        assert!(expand(&json!([[1, "a"], [2, 3]])).is_err());
    }
}
