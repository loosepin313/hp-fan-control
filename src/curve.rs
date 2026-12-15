//! Piecewise-linear fan curve with 2 °C ramp-down hysteresis and a
//! sensor-fault failsafe, ported from the Windows app's `FanCurveEngine`.

use crate::hardware::{
    MAX_DUTY_PCT, MAX_INVALID_TEMP_STREAK, MIN_DUTY_PCT, SENSOR_FAULT_FALLBACK_DUTY,
};

/// Downward hysteresis band (°C) before the curve ramps back down.
pub const HYSTERESIS_C: f64 = 2.0;
/// Duty used when no valid curve points exist.
pub const DEFAULT_FALLBACK_DUTY: i32 = 15;

/// One temperature → duty point on the curve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurvePoint {
    /// CPU temperature threshold in °C (0-125).
    pub temp_c: f64,
    /// Target effective fan duty percentage (5-100).
    pub duty_pct: i32,
}

/// Stateful curve evaluator: tracks hysteresis temperature and the
/// consecutive-invalid-read streak between polls.
pub struct CurveEngine {
    /// Sorted by temperature, duties forced non-decreasing.
    points: Vec<CurvePoint>,
    effective_temp: f64,
    invalid_streak: u32,
}

impl CurveEngine {
    pub fn new(points: Vec<CurvePoint>) -> Self {
        let mut points = points;
        points.sort_by(|a, b| {
            a.temp_c
                .partial_cmp(&b.temp_c)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Enforce non-decreasing duty percentages without mutating the caller's intent.
        let mut prev = MIN_DUTY_PCT;
        for point in &mut points {
            point.duty_pct = point.duty_pct.clamp(MIN_DUTY_PCT, MAX_DUTY_PCT);
            if point.duty_pct < prev {
                point.duty_pct = prev;
            }
            prev = point.duty_pct;
        }

        Self {
            points,
            effective_temp: 0.0,
            invalid_streak: 0,
        }
    }

    /// Computes the target duty percentage for a live CPU temperature.
    ///
    /// `live_temp_c <= 0` signals an invalid sensor read; after
    /// [`MAX_INVALID_TEMP_STREAK`] consecutive invalid reads the result is
    /// floored at [`SENSOR_FAULT_FALLBACK_DUTY`] instead of freezing at idle.
    pub fn evaluate(&mut self, live_temp_c: i32) -> i32 {
        if self.points.is_empty() {
            return DEFAULT_FALLBACK_DUTY.clamp(MIN_DUTY_PCT, MAX_DUTY_PCT);
        }

        let sensor_fault = self.update_hysteresis(live_temp_c);
        let mut duty = self.interpolate(self.effective_temp);

        if sensor_fault {
            duty = duty.max(SENSOR_FAULT_FALLBACK_DUTY);
        }
        duty.clamp(MIN_DUTY_PCT, MAX_DUTY_PCT)
    }

    /// Updates the 2 °C downward hysteresis temperature and the
    /// consecutive-invalid-reading streak. Returns true when the sensor
    /// fault failsafe is active.
    fn update_hysteresis(&mut self, live_temp_c: i32) -> bool {
        if live_temp_c > 0 {
            self.invalid_streak = 0;
            let live = live_temp_c as f64;
            if self.effective_temp <= 0.0 || live > self.effective_temp {
                // Temperatures always ramp up immediately.
                self.effective_temp = live;
            } else if live <= self.effective_temp - HYSTERESIS_C {
                // Ramp down only after a 2 °C drop.
                self.effective_temp = live;
            }
        } else if self.invalid_streak < MAX_INVALID_TEMP_STREAK {
            self.invalid_streak += 1;
        }
        self.invalid_streak >= MAX_INVALID_TEMP_STREAK
    }

    /// Piecewise linear interpolation across the sorted curve points.
    fn interpolate(&self, temp: f64) -> i32 {
        let pts = &self.points;
        let last = pts.len() - 1;

        if temp <= 0.0 || temp <= pts[0].temp_c {
            return pts[0].duty_pct;
        }
        if temp >= pts[last].temp_c {
            return pts[last].duty_pct;
        }

        for i in 0..last {
            let (a, b) = (pts[i], pts[i + 1]);
            if temp >= a.temp_c && temp <= b.temp_c {
                let span = b.temp_c - a.temp_c;
                if span <= 0.0 {
                    return a.duty_pct.max(b.duty_pct);
                }
                let ratio = (temp - a.temp_c) / span;
                let duty = a.duty_pct as f64 + ratio * (b.duty_pct - a.duty_pct) as f64;
                return duty.round() as i32;
            }
        }
        pts[0].duty_pct
    }
}

/// Parses a curve spec like `38:15,55:32,70:62,82:100` (temperature:duty,
/// comma separated, ascending or not — the engine sorts it).
pub fn parse_curve_points(spec: &str) -> Result<Vec<CurvePoint>, String> {
    let mut points = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (temp_s, duty_s) = part
            .split_once(':')
            .ok_or_else(|| format!("invalid curve point '{part}' (expected TEMP:DUTY)"))?;
        let temp_c: f64 = temp_s
            .trim()
            .parse()
            .map_err(|_| format!("invalid curve temperature '{temp_s}'"))?;
        let duty_pct: i32 = duty_s
            .trim()
            .parse()
            .map_err(|_| format!("invalid curve duty '{duty_s}'"))?;

        if !(0.0..=125.0).contains(&temp_c) {
            return Err(format!("curve temperature {temp_c} °C out of range (0-125)"));
        }
        if !(MIN_DUTY_PCT..=MAX_DUTY_PCT).contains(&duty_pct) {
            return Err(format!("curve duty {duty_pct}% out of range (5-100)"));
        }
        points.push(CurvePoint { temp_c, duty_pct });
    }

    if points.len() < 2 {
        return Err("a curve needs at least 2 points (e.g. 38:15,82:100)".to_string());
    }
    if points.len() > 8 {
        return Err("a curve supports at most 8 points".to_string());
    }
    Ok(points)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_points() -> Vec<CurvePoint> {
        vec![
            CurvePoint { temp_c: 38.0, duty_pct: 15 },
            CurvePoint { temp_c: 55.0, duty_pct: 32 },
            CurvePoint { temp_c: 70.0, duty_pct: 62 },
            CurvePoint { temp_c: 82.0, duty_pct: 100 },
        ]
    }

    #[test]
    fn interpolates_between_points() {
        let mut engine = CurveEngine::new(default_points());
        assert_eq!(engine.evaluate(20), 15); // below first point
        assert_eq!(engine.evaluate(38), 15); // exactly first point
        assert_eq!(engine.evaluate(46), 23); // midpoint 38..55 -> 15 + 8/17*17 = 23
        assert_eq!(engine.evaluate(55), 32);
        assert_eq!(engine.evaluate(70), 62);
        assert_eq!(engine.evaluate(95), 100); // above last point
    }

    #[test]
    fn duties_are_forced_monotonic() {
        let points = vec![
            CurvePoint { temp_c: 30.0, duty_pct: 50 },
            CurvePoint { temp_c: 60.0, duty_pct: 20 }, // dips — must be raised
            CurvePoint { temp_c: 90.0, duty_pct: 80 },
        ];
        let mut engine = CurveEngine::new(points);
        assert_eq!(engine.evaluate(60), 50);
        assert_eq!(engine.evaluate(90), 80);
    }

    #[test]
    fn hysteresis_delays_ramp_down() {
        let mut engine = CurveEngine::new(default_points());
        assert_eq!(engine.evaluate(70), 62);
        // 69 °C is within the 2 °C band: duty stays at the 70 °C value.
        assert_eq!(engine.evaluate(69), 62);
        // 68 °C crosses the band: ramps down along the curve.
        assert_eq!(engine.evaluate(68), 58); // 32 + 13/15*30 = 58
    }

    #[test]
    fn sensor_fault_failsafe() {
        let mut engine = CurveEngine::new(default_points());
        assert_eq!(engine.evaluate(0), 15); // first invalid read: no change yet
        assert_eq!(engine.evaluate(0), 15);
        // Third consecutive invalid read engages the 60% failsafe.
        assert_eq!(engine.evaluate(0), 60);
        // A valid read clears the streak (40 °C interpolates to 17%).
        assert_eq!(engine.evaluate(40), 17);
    }

    #[test]
    fn parses_curve_spec() {
        let points = parse_curve_points("38:15, 55:32,70:62,82:100").unwrap();
        assert_eq!(points.len(), 4);
        assert_eq!(points[0], CurvePoint { temp_c: 38.0, duty_pct: 15 });

        assert!(parse_curve_points("38:15").is_err()); // too few
        assert!(parse_curve_points("38").is_err()); // malformed
        assert!(parse_curve_points("38:150").is_err()); // duty out of range
        assert!(parse_curve_points("abc:15").is_err()); // bad temperature
    }
}