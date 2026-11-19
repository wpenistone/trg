use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

/// Robust non-parametric distribution summary (`p99` reported once `n >= 100`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Dist {
    pub n: usize,
    pub min: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99: Option<f64>,
    pub max: f64,
    pub mean: f64,
    pub stddev: f64,
    /// Median absolute deviation around `p50`.
    pub mad: f64,
    /// `mad / p50` when `p50 > 0`, used as primary noise indicator.
    pub relative_mad: f64,
}

impl Dist {
    /// Summarize finite sample values into robust quantiles and MAD dispersion.
    pub fn from_values(values: &[f64]) -> Self {
        let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
        if sorted.is_empty() {
            return Self::default();
        }
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        let n = sorted.len();
        let sum: f64 = sorted.iter().sum();
        let mean = sum / n as f64;
        let var = sorted.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64;
        let p50 = quantile(&sorted, 0.50);
        let mut devs: Vec<f64> = sorted.iter().map(|x| (x - p50).abs()).collect();
        devs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        let mad = quantile(&devs, 0.50);
        let relative_mad = if p50 > 0.0 { mad / p50 } else { 0.0 };
        let p99 = (n >= 100).then(|| quantile(&sorted, 0.99));
        Self {
            n,
            min: sorted[0],
            p50,
            p90: quantile(&sorted, 0.90),
            p95: quantile(&sorted, 0.95),
            p99,
            max: sorted[n - 1],
            mean,
            stddev: var.sqrt(),
            mad,
            relative_mad,
        }
    }
}

/// Candidate-minus-baseline exterior sensor deltas (`< 0` means candidate used less resource).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SensorComparison {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_delta_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms_delta: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joules_per_op_delta: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub major_page_faults_delta: Option<i64>,
}

/// Paired or unpaired A/B comparison of candidate vs baseline latencies and resources.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PairedComparison {
    pub pairs: usize,
    pub baseline_p50_us: f64,
    pub candidate_p50_us: f64,
    pub baseline_p95_us: f64,
    pub candidate_p95_us: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_p99_us: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_p99_us: Option<f64>,
    /// Median ratio `candidate / baseline` (`< 1.0` means faster).
    pub median_ratio: f64,
    /// Deterministic block-bootstrap confidence interval `(lo, hi)` for `median_ratio`.
    pub ci95_ratio: (f64, f64),
    /// Deterministic block-bootstrap confidence interval `(lo, hi)` for `cand_p95 / base_p95`.
    #[serde(default)]
    pub p95_ci95_ratio: (f64, f64),
    /// Speedup fraction `(baseline - candidate) / baseline` (`+0.10` = 10% faster).
    pub speedup_fraction: f64,
    /// p95 change fraction `(cand_p95 - base_p95) / base_p95` (`> 0` is tail regression).
    pub p95_change_fraction: f64,
    /// p99 change fraction `(cand_p99 - base_p99) / base_p99` when both distributions have `p99`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_change_fraction: Option<f64>,
    /// Fraction of comparisons where candidate was strictly faster than baseline.
    pub win_rate: f64,
    /// `true` when the p50 CI strictly excludes `1.0` beyond `min_effect`.
    pub statistically_significant: bool,
    /// `true` when the p95 CI strictly excludes `1.0` (independent of p50 significance).
    #[serde(default)]
    pub p95_statistically_significant: bool,
    /// `"paired"` (ABBA interleaved) or `"unpaired"` (stored baseline two-sample comparison).
    #[serde(default)]
    pub comparison_mode: String,
    /// Multi-objective exterior sensor deltas (RSS, CPU, energy, major faults) when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensor_delta: Option<SensorComparison>,
}

impl PairedComparison {
    /// Compare paired `(baseline_us, candidate_us)` samples with deterministic block-bootstrap CI.
    pub fn compute(baseline: &[f64], candidate: &[f64], min_effect: f64) -> Self {
        Self::compute_with_alpha(baseline, candidate, min_effect, 0.05)
    }

    /// Compare paired `(baseline_us, candidate_us)` samples at significance level `alpha`.
    pub fn compute_with_alpha(
        baseline: &[f64],
        candidate: &[f64],
        min_effect: f64,
        alpha: f64,
    ) -> Self {
        let b_dist = Dist::from_values(baseline);
        let c_dist = Dist::from_values(candidate);
        let pairs = baseline.len().min(candidate.len());
        if pairs == 0 {
            return Self::default();
        }
        let mut ratios = Vec::with_capacity(pairs);
        let mut clean_pairs = Vec::with_capacity(pairs);
        let mut wins = 0usize;
        for i in 0..pairs {
            let b = baseline[i];
            let c = candidate[i];
            if b.is_finite() && c.is_finite() && b > 0.0 {
                ratios.push(c / b);
                clean_pairs.push((b, c));
                if c < b {
                    wins += 1;
                }
            }
        }
        if ratios.is_empty() {
            return Self::default();
        }
        let alpha = alpha.clamp(1e-4, 0.25);
        let mut sorted = ratios.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        let median_ratio = quantile(&sorted, 0.50);
        let ci95_ratio = block_bootstrap_median_ci(&ratios, alpha);
        let p95_ci95_ratio = block_bootstrap_paired_p95_ratio_ci(&clean_pairs, alpha);
        let speedup_fraction = 1.0 - median_ratio;
        let p95_change_fraction = if b_dist.p95 > 0.0 {
            (c_dist.p95 - b_dist.p95) / b_dist.p95
        } else {
            0.0
        };
        let p99_change_fraction = match (b_dist.p99, c_dist.p99) {
            (Some(b99), Some(c99)) if b99 > 0.0 => Some((c99 - b99) / b99),
            _ => None,
        };
        let win_rate = wins as f64 / ratios.len() as f64;
        let improved_sig = ci95_ratio.1 < (1.0 - min_effect);
        let regressed_sig = ci95_ratio.0 > (1.0 + min_effect);
        let p95_statistically_significant = p95_ci95_ratio.0 > 1.0 || p95_ci95_ratio.1 < 1.0;

        Self {
            pairs: ratios.len(),
            baseline_p50_us: b_dist.p50,
            candidate_p50_us: c_dist.p50,
            baseline_p95_us: b_dist.p95,
            candidate_p95_us: c_dist.p95,
            baseline_p99_us: b_dist.p99,
            candidate_p99_us: c_dist.p99,
            median_ratio,
            ci95_ratio,
            p95_ci95_ratio,
            speedup_fraction,
            p95_change_fraction,
            p99_change_fraction,
            win_rate,
            statistically_significant: improved_sig || regressed_sig,
            p95_statistically_significant,
            comparison_mode: String::from("paired"),
            sensor_delta: None,
        }
    }

    /// Compare two independent (non-interleaved) runs using all samples via two-sample block bootstrap.
    pub fn compute_unpaired(
        baseline: &[f64],
        candidate: &[f64],
        min_effect: f64,
        alpha: f64,
    ) -> Self {
        let base_clean: Vec<f64> = baseline
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .collect();
        let cand_clean: Vec<f64> = candidate
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .collect();
        if base_clean.is_empty() || cand_clean.is_empty() {
            return Self::default();
        }
        let b_dist = Dist::from_values(&base_clean);
        let c_dist = Dist::from_values(&cand_clean);
        let alpha = alpha.clamp(1e-4, 0.25);
        let median_ratio = if b_dist.p50 > 0.0 {
            c_dist.p50 / b_dist.p50
        } else {
            1.0
        };
        let (ci95_ratio, p95_ci95_ratio) =
            two_sample_block_bootstrap_ci(&base_clean, &cand_clean, alpha);
        let speedup_fraction = 1.0 - median_ratio;
        let p95_change_fraction = if b_dist.p95 > 0.0 {
            (c_dist.p95 - b_dist.p95) / b_dist.p95
        } else {
            0.0
        };
        let p99_change_fraction = match (b_dist.p99, c_dist.p99) {
            (Some(b99), Some(c99)) if b99 > 0.0 => Some((c99 - b99) / b99),
            _ => None,
        };
        let mut wins = 0usize;
        let total = base_clean.len().saturating_mul(cand_clean.len()).max(1);
        for &c in &cand_clean {
            for &b in &base_clean {
                if c < b {
                    wins += 1;
                }
            }
        }
        let win_rate = wins as f64 / total as f64;
        let improved_sig = ci95_ratio.1 < (1.0 - min_effect);
        let regressed_sig = ci95_ratio.0 > (1.0 + min_effect);
        let p95_statistically_significant = p95_ci95_ratio.0 > 1.0 || p95_ci95_ratio.1 < 1.0;

        Self {
            pairs: base_clean.len().min(cand_clean.len()),
            baseline_p50_us: b_dist.p50,
            candidate_p50_us: c_dist.p50,
            baseline_p95_us: b_dist.p95,
            candidate_p95_us: c_dist.p95,
            baseline_p99_us: b_dist.p99,
            candidate_p99_us: c_dist.p99,
            median_ratio,
            ci95_ratio,
            p95_ci95_ratio,
            speedup_fraction,
            p95_change_fraction,
            p99_change_fraction,
            win_rate,
            statistically_significant: improved_sig || regressed_sig,
            p95_statistically_significant,
            comparison_mode: String::from("unpaired"),
            sensor_delta: None,
        }
    }
}

/// Detect intra-run non-stationarity / PL2->PL1 thermal soak by comparing last vs first quarter medians.
pub fn thermal_drift_ratio(samples: &[f64]) -> Option<f64> {
    let clean: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if clean.len() < 8 {
        return None;
    }
    let q = (clean.len() / 4).max(2);
    let mut first = clean[..q].to_vec();
    let mut last = clean[clean.len() - q..].to_vec();
    first.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    last.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let m1 = quantile(&first, 0.50);
    let m4 = quantile(&last, 0.50);
    (m1 > 0.0).then_some((m4 - m1) / m1)
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = (sorted.len() - 1) as f64 * q.clamp(0.0, 1.0);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
    }
}

fn next_rand(state: &mut u64) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state as usize
}

fn block_len_for(n: usize) -> usize {
    ((n as f64).cbrt().round() as usize).clamp(1, n.max(1))
}

fn block_resample<T: Copy>(src: &[T], block_len: usize, state: &mut u64, out: &mut Vec<T>) {
    let n = src.len();
    out.clear();
    while out.len() < n {
        let start = next_rand(state) % n;
        for off in 0..block_len {
            if out.len() >= n {
                break;
            }
            out.push(src[(start + off) % n]);
        }
    }
}

fn block_bootstrap_median_ci(samples: &[f64], alpha: f64) -> (f64, f64) {
    const RESAMPLES: usize = 2_000;
    let n = samples.len();
    if n <= 1 {
        let v = samples.first().copied().unwrap_or(1.0);
        return (v, v);
    }
    let block_len = block_len_for(n);
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15 ^ (n as u64);
    let mut scratch = Vec::with_capacity(n);
    let mut medians = Vec::with_capacity(RESAMPLES);
    for _ in 0..RESAMPLES {
        block_resample(samples, block_len, &mut state, &mut scratch);
        scratch.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        medians.push(quantile(&scratch, 0.50));
    }
    medians.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    (
        quantile(&medians, alpha / 2.0),
        quantile(&medians, 1.0 - alpha / 2.0),
    )
}

fn block_bootstrap_paired_p95_ratio_ci(pairs: &[(f64, f64)], alpha: f64) -> (f64, f64) {
    const RESAMPLES: usize = 2_000;
    let n = pairs.len();
    if n <= 1 {
        let r = pairs
            .first()
            .filter(|(b, _)| *b > 0.0)
            .map_or(1.0, |(b, c)| c / b);
        return (r, r);
    }
    let block_len = block_len_for(n);
    let mut state: u64 = 0xD1B5_4A32_D192_ED03 ^ (n as u64);
    let mut sampled = Vec::with_capacity(n);
    let mut b_buf = Vec::with_capacity(n);
    let mut c_buf = Vec::with_capacity(n);
    let mut ratios = Vec::with_capacity(RESAMPLES);
    for _ in 0..RESAMPLES {
        block_resample(pairs, block_len, &mut state, &mut sampled);
        b_buf.clear();
        c_buf.clear();
        for &(b, c) in &sampled {
            b_buf.push(b);
            c_buf.push(c);
        }
        b_buf.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        c_buf.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        let bp95 = quantile(&b_buf, 0.95);
        if bp95 > 0.0 {
            ratios.push(quantile(&c_buf, 0.95) / bp95);
        }
    }
    if ratios.is_empty() {
        return (1.0, 1.0);
    }
    ratios.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    (
        quantile(&ratios, alpha / 2.0),
        quantile(&ratios, 1.0 - alpha / 2.0),
    )
}

fn two_sample_block_bootstrap_ci(
    baseline: &[f64],
    candidate: &[f64],
    alpha: f64,
) -> ((f64, f64), (f64, f64)) {
    const RESAMPLES: usize = 2_000;
    let nb = baseline.len();
    let nc = candidate.len();
    let bl_b = block_len_for(nb);
    let bl_c = block_len_for(nc);
    let mut state: u64 = 0x517C_C1B7_2722_0A95 ^ ((nb as u64) << 16) ^ (nc as u64);
    let mut b_buf = Vec::with_capacity(nb);
    let mut c_buf = Vec::with_capacity(nc);
    let mut p50_ratios = Vec::with_capacity(RESAMPLES);
    let mut p95_ratios = Vec::with_capacity(RESAMPLES);
    for _ in 0..RESAMPLES {
        block_resample(baseline, bl_b, &mut state, &mut b_buf);
        block_resample(candidate, bl_c, &mut state, &mut c_buf);
        b_buf.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        c_buf.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        let bp50 = quantile(&b_buf, 0.50);
        let bp95 = quantile(&b_buf, 0.95);
        if bp50 > 0.0 {
            p50_ratios.push(quantile(&c_buf, 0.50) / bp50);
        }
        if bp95 > 0.0 {
            p95_ratios.push(quantile(&c_buf, 0.95) / bp95);
        }
    }
    p50_ratios.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    p95_ratios.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let ci50 = if p50_ratios.is_empty() {
        (1.0, 1.0)
    } else {
        (
            quantile(&p50_ratios, alpha / 2.0),
            quantile(&p50_ratios, 1.0 - alpha / 2.0),
        )
    };
    let ci95 = if p95_ratios.is_empty() {
        (1.0, 1.0)
    } else {
        (
            quantile(&p95_ratios, alpha / 2.0),
            quantile(&p95_ratios, 1.0 - alpha / 2.0),
        )
    };
    (ci50, ci95)
}
