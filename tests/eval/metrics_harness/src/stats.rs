//! 延迟统计辅助（逻辑层单元测试；已知输入可手算验证）。

/// 最近秩（nearest-rank）百分位：样本排序后取 `index = ceil(p/100 * n) - 1`。
///
/// 空样本 → `None`。单位由调用方约定（本 harness 用毫秒）。
pub fn percentile_ms(samples_ms: &[f64], p: f64) -> Option<f64> {
    if samples_ms.is_empty() {
        return None;
    }
    let mut sorted = samples_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    // p ∈ (0, 100] → rank ∈ [1, n]；夹紧防御 p=0 / 浮点越界。
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[index])
}

/// 中位数：奇数样本 = 中间元素；偶数样本 = 中间两元素均值（标准中位数，
/// 与 nearest-rank P50 在偶数样本时相差半个秩——统计惯例，文档化）。
pub fn median_ms(samples_ms: &[f64]) -> Option<f64> {
    if samples_ms.is_empty() {
        return None;
    }
    let mut sorted = samples_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    if n % 2 == 1 {
        Some(sorted[n / 2])
    } else {
        Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p95_of_1_to_100_is_95() {
        let s: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        // nearest-rank：ceil(0.95 * 100) - 1 = 94 → 排序后第 95 个 = 95。
        assert_eq!(percentile_ms(&s, 95.0), Some(95.0));
    }

    #[test]
    fn median_of_1_to_100_is_50_5() {
        let s: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        // 偶数样本：(50 + 51) / 2 = 50.5。
        assert_eq!(median_ms(&s), Some(50.5));
    }

    #[test]
    fn p95_of_three_samples_is_max() {
        // ceil(0.95 * 3) - 1 = 2 → 最大元素（乱序输入先排序）。
        assert_eq!(percentile_ms(&[3.0, 1.0, 2.0], 95.0), Some(3.0));
        assert_eq!(percentile_ms(&[1.0, 2.0, 3.0], 95.0), Some(3.0));
    }

    #[test]
    fn single_sample_is_itself() {
        assert_eq!(percentile_ms(&[7.5], 95.0), Some(7.5));
        assert_eq!(median_ms(&[7.5]), Some(7.5));
    }

    #[test]
    fn empty_is_none() {
        assert_eq!(percentile_ms(&[], 95.0), None);
        assert_eq!(median_ms(&[]), None);
    }

    #[test]
    fn median_of_even_unsorted() {
        // 排序 [1,2,3,4] → (2 + 3) / 2 = 2.5。
        assert_eq!(median_ms(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
    }
}
