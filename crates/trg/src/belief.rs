pub(crate) const MAD_TO_SIGMA: f64 = 1.253_314_137_315_500_2;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Belief {
    pub(crate) center: f64,
    pub(crate) spread: Option<f64>,
    pub(crate) mass: f64,
    pub(crate) residual: f64,
    cusum_pos: f64,
    cusum_neg: f64,
}

impl Belief {
    pub(crate) fn sigma(&self) -> Option<f64> {
        self.spread.map(|s| s * MAD_TO_SIGMA)
    }

    // Huber-Minimax robust update + two-sided Page-Hinkley CUSUM regime-shift detector.
    pub(crate) fn fold(&mut self, reading: f64, weight: Option<f64>) {
        if !reading.is_finite() {
            return;
        }
        let weight = match weight {
            None => 1.0,
            Some(weight) if weight.is_finite() && weight >= 0.0 => weight,
            Some(_) => return,
        };
        if weight == 0.0 {
            return;
        }
        if self.mass == 0.0 {
            self.center = reading;
            self.mass = weight;
            self.residual = 0.0;
            self.cusum_pos = 0.0;
            self.cusum_neg = 0.0;
            return;
        }

        let raw_r = reading - self.center;
        if !raw_r.is_finite() {
            let next_mass = self.mass + weight;
            let step = if next_mass.is_finite() && next_mass > 0.0 {
                self.mass = next_mass;
                (weight / self.mass).clamp(0.0, 1.0)
            } else {
                self.mass = weight;
                1.0
            };
            let half_dev = (reading * 0.5 - self.center * 0.5).abs();
            let next_center = self.center * (1.0 - step) + reading * step;
            self.center = if next_center.is_finite() {
                next_center
            } else {
                reading
            };
            let prior = self.spread.unwrap_or(0.0);
            let next_spread = prior * (1.0 - step) + half_dev * step;
            self.spread = Some(if next_spread.is_finite() {
                next_spread
            } else {
                half_dev
            });
            let rem = reading - self.center;
            self.residual = if rem.is_finite() {
                rem
            } else {
                reading * 0.5 - self.center * 0.5
            };
            return;
        }

        // Bootstrap second reading with exact conjugate mean update and zero CUSUM pre-charge.
        let Some(prior_spread) = self.spread else {
            let next_mass = self.mass + weight;
            let alpha = if next_mass.is_finite() && next_mass > 0.0 {
                self.mass = next_mass;
                (weight / self.mass).clamp(0.0, 1.0)
            } else {
                self.mass = weight;
                1.0
            };
            let spread = raw_r.abs() * alpha;
            self.spread = Some(spread);
            self.center += raw_r * alpha;
            self.residual = reading - self.center;
            self.cusum_pos = 0.0;
            self.cusum_neg = 0.0;
            return;
        };

        // Effective scale floor prevents zero-spread lockup on constant series before a real jump.
        let scale_floor = self.center.abs().max(1.0) * 1e-6;
        let sigma = (prior_spread * MAD_TO_SIGMA).max(scale_floor);
        let huber_cap = 2.0 * sigma;
        let drift = 0.5 * sigma;
        let capped_r = raw_r.clamp(-huber_cap, huber_cap);

        // Clamp CUSUM vote to <= 1.0 so a single moderately weighted outlier cannot bypass Huber.
        let cusum_w = weight.min(1.0);
        if raw_r > 0.0 {
            self.cusum_pos = (self.cusum_pos + cusum_w * (capped_r - drift)).max(0.0);
            self.cusum_neg =
                (self.cusum_neg - cusum_w * (raw_r.abs().min(huber_cap) + drift)).max(0.0);
        } else if raw_r < 0.0 {
            self.cusum_neg = (self.cusum_neg + cusum_w * (-capped_r - drift)).max(0.0);
            self.cusum_pos =
                (self.cusum_pos - cusum_w * (raw_r.abs().min(huber_cap) + drift)).max(0.0);
        } else {
            self.cusum_pos = (self.cusum_pos - cusum_w * drift).max(0.0);
            self.cusum_neg = (self.cusum_neg - cusum_w * drift).max(0.0);
        }

        let cusum_threshold = 2.5 * sigma;
        let overwhelming = weight >= 1e6 * self.mass.max(1.0);
        let regime_shift =
            overwhelming || self.cusum_pos > cusum_threshold || self.cusum_neg > cusum_threshold;

        if regime_shift {
            let retained = (self.mass * 0.25).min(0.25);
            let next_mass = retained + weight;
            let step = if next_mass.is_finite() && next_mass > 0.0 {
                self.mass = next_mass;
                (weight / self.mass).clamp(0.5, 1.0)
            } else {
                self.mass = weight;
                1.0
            };
            let next_center = self.center + raw_r * step;
            self.center = if next_center.is_finite() {
                next_center
            } else {
                reading
            };
            // Freeze spread on CUSUM step reset so jump height does not blind subsequent shifts.
            if overwhelming {
                let next_spread = prior_spread + (raw_r.abs() - prior_spread) * step;
                if next_spread.is_finite() {
                    self.spread = Some(next_spread);
                }
            }
            self.cusum_pos = 0.0;
            self.cusum_neg = 0.0;
        } else {
            let next_mass = self.mass + weight;
            let alpha = if next_mass.is_finite() && next_mass > 0.0 {
                self.mass = next_mass;
                (weight / self.mass).clamp(0.0, 1.0)
            } else {
                self.mass = weight;
                1.0
            };
            let next_center = self.center + capped_r * alpha;
            self.center = if next_center.is_finite() {
                next_center
            } else {
                self.center * (1.0 - alpha) + reading * alpha
            };
            let next_spread = prior_spread + (capped_r.abs() - prior_spread) * alpha;
            self.spread = Some(if next_spread.is_finite() {
                next_spread
            } else {
                prior_spread
            });
        }
        let rem = reading - self.center;
        self.residual = if rem.is_finite() {
            rem
        } else {
            reading * 0.5 - self.center * 0.5
        };
    }

    // Decay sample mass and CUSUM without shrinking estimated process spread during idle periods.
    pub(crate) fn decay(&mut self, retention: f64) {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) || self.mass == 0.0 {
            return;
        }
        if retention == 0.0 {
            self.mass = 0.0;
            self.spread = None;
            self.residual = 0.0;
            self.cusum_pos = 0.0;
            self.cusum_neg = 0.0;
            return;
        }
        self.mass *= retention;
        self.residual *= retention;
        self.cusum_pos *= retention;
        self.cusum_neg *= retention;
    }

    // Mean-reverting decay pulling center smoothly back toward `prior` to prevent starvation.
    pub(crate) fn decay_toward(&mut self, retention: f64, prior: f64) {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) || self.mass == 0.0 {
            return;
        }
        self.decay(retention);
        if self.mass > 0.0 && prior.is_finite() {
            let next = prior + retention * (self.center - prior);
            if next.is_finite() {
                self.center = next;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Belief;

    #[test]
    fn huber_rejects_single_outlier_and_cusum_tracks_confirmed_regime_shift() {
        let mut belief = Belief::default();
        for i in 0..100 {
            belief.fold(if i % 2 == 0 { 0.99 } else { 1.01 }, None);
        }
        // Single moderately weighted outlier must not bypass Huber protection.
        belief.fold(100.0, Some(2.0));
        assert!(
            belief.center < 1.1,
            "outlier snapped center to {}",
            belief.center
        );
        assert!(belief.spread.unwrap() < 0.05);

        // Consecutive shifted readings trip Page-Hinkley CUSUM without polluting noise spread.
        belief.fold(100.0, None);
        belief.fold(100.0, None);
        assert!(belief.center > 60.0, "center={}", belief.center);
        assert!(
            belief.spread.unwrap() < 0.1,
            "jump polluted spread: {:?}",
            belief.spread
        );
    }

    #[test]
    fn idle_decay_preserves_spread_and_decay_toward_reverts_center() {
        let mut belief = Belief::default();
        belief.fold(0.0, None);
        belief.fold(0.2, None);
        let spread_before = belief.spread;
        belief.decay(0.5);
        assert_eq!(belief.spread, spread_before);
        assert!((belief.mass - 1.0).abs() < 1e-12);

        belief.decay_toward(0.5, 1.0);
        assert!(
            (belief.center - 0.55).abs() < 1e-12,
            "center={}",
            belief.center
        );
    }

    #[test]
    fn stationary_oscillation_never_trips_cusum() {
        let mut belief = Belief::default();
        for reading in [0.5, 1.5, 0.5, 1.5, 0.5, 1.5, 0.5, 1.5, 0.5, 1.5] {
            belief.fold(reading, None);
        }
        assert!(
            (belief.center - 1.0).abs() < 0.15,
            "center={}",
            belief.center
        );
    }
}
