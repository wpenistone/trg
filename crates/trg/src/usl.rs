/// Online Universal Scalability Law (USL) model capturing contention (`alpha`) and coherency (`beta`).
#[derive(Clone, Debug, PartialEq)]
pub struct UslModel {
    alpha: f64,
    beta: f64,
    base_throughput: Option<f64>,
    base_mass: f64,
    // 2x2 normal-equation sufficient statistics for y = alpha*(P-1) + beta*P*(P-1).
    s00: f64,
    s01: f64,
    s11: f64,
    b0: f64,
    b1: f64,
}

impl Default for UslModel {
    fn default() -> Self {
        Self::new(0.0, 0.0)
    }
}

impl UslModel {
    /// Create a USL model seeded with serial contention `alpha in [0, 1)` and coherency `beta >= 0`.
    pub fn new(alpha: f64, beta: f64) -> Self {
        let a = if alpha.is_finite() {
            alpha.clamp(0.0, 0.999)
        } else {
            0.0
        };
        let b = if beta.is_finite() && beta >= 0.0 {
            beta
        } else {
            0.0
        };
        Self {
            alpha: a,
            beta: b,
            base_throughput: None,
            base_mass: 0.0,
            s00: RIDGE,
            s01: 0.0,
            s11: RIDGE,
            b0: RIDGE * a,
            b1: RIDGE * b,
        }
    }

    /// Current serial contention fraction `alpha in [0, 1)`.
    pub fn alpha(&self) -> f64 {
        self.alpha
    }

    /// Current pairwise coherency / retrograde scaling coefficient `beta >= 0`.
    pub fn beta(&self) -> f64 {
        self.beta
    }

    /// Predicted USL speedup `P / (1 + alpha*(P-1) + beta*P*(P-1))`.
    pub fn speedup(&self, threads: usize) -> f64 {
        let p = threads.max(1) as f64;
        let denom = 1.0 + self.alpha * (p - 1.0) + self.beta * p * (p - 1.0);
        if denom.is_finite() && denom > 0.0 {
            p / denom
        } else {
            1.0
        }
    }

    /// Peak-throughput thread count `floor(sqrt((1 - alpha) / beta))` clamped to `1..=max_threads`.
    pub fn optimal_threads(&self, max_threads: usize) -> usize {
        usl_thread_cap(max_threads, self.alpha, self.beta)
    }

    /// Fold an observed `(threads, throughput)` measurement to learn `(alpha, beta)` online.
    pub fn observe(&mut self, threads: usize, throughput: f64) {
        if !throughput.is_finite() || throughput <= 0.0 {
            return;
        }
        let p = threads.max(1);
        if p == 1 {
            self.base_mass = (self.base_mass * FORGET + 1.0).max(1.0);
            let step = 1.0 / self.base_mass;
            self.base_throughput = Some(match self.base_throughput {
                Some(prev) => prev + (throughput - prev) * step,
                None => throughput,
            });
            return;
        }
        let base = match self.base_throughput {
            Some(b) if b > 0.0 => b,
            _ => {
                // Infer single-thread baseline from initial parallel observation under current speedup.
                let est = throughput / self.speedup(p).max(1e-6);
                self.base_throughput = Some(est);
                self.base_mass = 0.5;
                est
            }
        };
        let pf = p as f64;
        let y = (pf * base / throughput - 1.0).max(0.0);
        if !y.is_finite() {
            return;
        }
        let x0 = pf - 1.0;
        let x1 = pf * (pf - 1.0);
        self.s00 = self.s00 * FORGET + x0 * x0;
        self.s01 = self.s01 * FORGET + x0 * x1;
        self.s11 = self.s11 * FORGET + x1 * x1;
        self.b0 = self.b0 * FORGET + x0 * y;
        self.b1 = self.b1 * FORGET + x1 * y;

        let det = self.s00 * self.s11 - self.s01 * self.s01;
        if det.is_finite() && det > 1e-12 {
            let a_hat = (self.s11 * self.b0 - self.s01 * self.b1) / det;
            let b_hat = (self.s00 * self.b1 - self.s01 * self.b0) / det;
            if a_hat.is_finite() && b_hat.is_finite() {
                self.alpha = a_hat.clamp(0.0, 0.999);
                self.beta = b_hat.max(0.0);
            }
        }
    }

    /// Decay accumulated normal-equation inertia by `retention`.
    pub fn decay(&mut self, retention: f64) {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) {
            return;
        }
        let r = retention.max(1e-3);
        self.base_mass *= r;
        self.s00 = (self.s00 * r).max(RIDGE);
        self.s01 *= r;
        self.s11 = (self.s11 * r).max(RIDGE);
        self.b0 = self.b0 * r + RIDGE * (1.0 - r) * self.alpha;
        self.b1 = self.b1 * r + RIDGE * (1.0 - r) * self.beta;
    }
}

/// Peak-throughput USL thread ceiling `floor(sqrt((1 - alpha) / beta))` clamped to `1..=max_threads`.
pub fn usl_thread_cap(max_threads: usize, alpha: f64, beta: f64) -> usize {
    let cap = max_threads.max(1);
    if !alpha.is_finite() || !beta.is_finite() || beta <= 1e-12 {
        return cap;
    }
    let a = alpha.clamp(0.0, 0.999);
    let peak = ((1.0 - a) / beta).sqrt().floor();
    if !peak.is_finite() || peak < 1.0 {
        1
    } else if peak >= cap as f64 {
        cap
    } else {
        peak as usize
    }
}

const RIDGE: f64 = 1e-2;
const FORGET: f64 = 0.98;

#[cfg(test)]
mod tests {
    use super::{UslModel, usl_thread_cap};

    #[test]
    fn usl_learns_retrograde_coherency_peak_online() {
        let true_a = 0.05;
        let true_b = 0.04; // Peak at sqrt(0.95 / 0.04) = 4.87 -> 4 threads.
        assert_eq!(usl_thread_cap(32, true_a, true_b), 4);

        let mut model = UslModel::default();
        let x1 = 1000.0;
        for _ in 0..20 {
            for p in [1usize, 2, 4, 8, 16] {
                let pf = p as f64;
                let throughput = x1 * pf / (1.0 + true_a * (pf - 1.0) + true_b * pf * (pf - 1.0));
                model.observe(p, throughput);
            }
        }
        assert!((model.alpha() - true_a).abs() < 0.02, "a={}", model.alpha());
        assert!((model.beta() - true_b).abs() < 0.01, "b={}", model.beta());
        assert_eq!(model.optimal_threads(32), 4);
    }
}
