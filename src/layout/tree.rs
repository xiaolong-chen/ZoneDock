//! 递归分区树与精确整数像素分配。

use serde::{Deserialize, Serialize};

use super::expr::{parse_size, SizeSpec};
use super::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// 从左到右的列。
    Horizontal,
    /// 从上到下的行。
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitChild {
    pub size: String,
    pub node: LayoutNode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum LayoutNode {
    Zone {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Split {
        direction: Direction,
        children: Vec<SplitChild>,
    },
}

impl LayoutNode {
    pub fn zone(label: Option<&str>) -> Self {
        Self::Zone {
            label: label.map(str::to_owned),
        }
    }

    pub fn split(direction: Direction, children: Vec<(&str, LayoutNode)>) -> Self {
        Self::Split {
            direction,
            children: children
                .into_iter()
                .map(|(size, node)| SplitChild {
                    size: size.to_string(),
                    node,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedZone {
    pub rect: Rect,
    pub label: Option<String>,
    /// 距离最近父级 `Split` 的尺寸表达式原文。
    pub size_expr: String,
    /// 从 1 开始的叶子顺序编号（先水平列、后垂直行）。
    pub index: usize,
}

/// 将分区树铺满 `work_area`。任何尺寸不足都只会产生零宽区域，不会以最小宽度为由拒绝。
pub fn compute_zones(
    root: &LayoutNode,
    work_area: Rect,
    dpi: i32,
    gap_px: i32,
) -> Result<Vec<ComputedZone>, String> {
    if dpi <= 0 {
        return Err(format!("DPI 必须为正整数，当前为 {dpi}"));
    }
    if gap_px < 0 {
        return Err(format!("zone_gap_px 不能为负数，当前为 {gap_px}"));
    }
    let mut zones = Vec::new();
    layout_node(
        root,
        work_area,
        dpi,
        gap_px,
        "100%",
        &mut zones,
    )?;
    Ok(zones)
}

fn layout_node(
    node: &LayoutNode,
    container: Rect,
    dpi: i32,
    gap_px: i32,
    size_expr: &str,
    out: &mut Vec<ComputedZone>,
) -> Result<(), String> {
    match node {
        LayoutNode::Zone { label } => {
            out.push(ComputedZone {
                rect: container,
                label: label.clone(),
                size_expr: size_expr.to_string(),
                index: out.len() + 1,
            });
            Ok(())
        }
        LayoutNode::Split {
            direction,
            children,
        } => {
            if children.is_empty() {
                return Err("Split 节点至少需要一个子节点".to_string());
            }
            let mut specs = Vec::with_capacity(children.len());
            for child in children {
                let spec = parse_size(&child.size).map_err(|error| {
                    format!("子节点尺寸 `{}` 无效：{error}", child.size)
                })?;
                specs.push(spec);
            }

            let (axis_start, axis_end, cross_start, cross_end) = match direction {
                Direction::Horizontal => (
                    container.left,
                    container.left.saturating_add(container.width()),
                    container.top,
                    container.top.saturating_add(container.height()),
                ),
                Direction::Vertical => (
                    container.top,
                    container.top.saturating_add(container.height()),
                    container.left,
                    container.left.saturating_add(container.width()),
                ),
            };
            let span = i64::from(axis_end) - i64::from(axis_start);
            let gaps = i64::from(gap_px).saturating_mul(children.len() as i64 - 1);
            let usable = span.saturating_sub(gaps).max(0);
            let allocations = allocate_lengths(&specs, usable, dpi)?;

            let mut cursor = i64::from(axis_start);
            for (child, &length) in children.iter().zip(allocations.iter()) {
                let start = cursor.min(i64::from(axis_end)).max(i64::from(axis_start));
                let end = cursor
                    .saturating_add(length)
                    .min(i64::from(axis_end))
                    .max(start);
                let rect = match direction {
                    Direction::Horizontal => Rect {
                        left: start as i32,
                        top: cross_start,
                        right: end as i32,
                        bottom: cross_end,
                    },
                    Direction::Vertical => Rect {
                        left: cross_start,
                        top: start as i32,
                        right: cross_end,
                        bottom: end as i32,
                    },
                };
                layout_node(&child.node, rect, dpi, gap_px, &child.size, out)?;
                cursor = cursor
                    .saturating_add(length)
                    .saturating_add(i64::from(gap_px));
            }
            Ok(())
        }
    }
}

/// 为每个直接子节点分配整数跨度。返回值的和严格等于 `usable`。
pub(crate) fn allocate_lengths(specs: &[SizeSpec], usable: i64, dpi: i32) -> Result<Vec<i64>, String> {
    let n = specs.len();
    let total = usable.max(0) as f64;
    let usable_i = usable.max(0);

    let mut fixed_raw = vec![0.0_f64; n];
    let mut percents = vec![0.0_f64; n];
    let mut is_auto = vec![false; n];
    let mut auto_count = 0_usize;

    for (index, spec) in specs.iter().enumerate() {
        match *spec {
            SizeSpec::Auto => {
                is_auto[index] = true;
                auto_count += 1;
            }
            SizeSpec::Percent(value) => {
                if !value.is_finite() || value < 0.0 {
                    return Err(format!("尺寸不能为负数或非有限数：{spec}"));
                }
                percents[index] = value;
            }
            SizeSpec::Px(value) | SizeSpec::Dip(value) => {
                if !value.is_finite() || value < 0.0 {
                    return Err(format!("尺寸不能为负数或非有限数：{spec}"));
                }
                let pixels = match *spec {
                    SizeSpec::Dip(_) => value * f64::from(dpi) / 96.0,
                    _ => value,
                };
                if !pixels.is_finite() {
                    return Err(format!("尺寸换算到物理像素时溢出：{spec}"));
                }
                // 单个固定量超过容器时无需保留更大的数值；上限不影响最终分配。
                fixed_raw[index] = pixels.min(total);
            }
        }
    }

    let fixed_sum: f64 = fixed_raw.iter().sum();
    let percent_sum: f64 = percents.iter().sum();
    let mut quotas = vec![0.0_f64; n];

    if fixed_sum > total {
        // 固定量本身都放不下：按比例收缩所有固定项，其余为 0。
        if fixed_sum > 0.0 {
            for i in 0..n {
                quotas[i] = total * (fixed_raw[i] / fixed_sum);
            }
        }
    } else if auto_count > 0 {
        for i in 0..n {
            quotas[i] = fixed_raw[i];
        }
        let available_after_fixed = total - fixed_sum;
        let mut raw_percent: Vec<f64> = percents
            .iter()
            .map(|p| total * p / 100.0)
            .collect();
        let raw_percent_sum: f64 = raw_percent.iter().sum();
        if raw_percent_sum > available_after_fixed && raw_percent_sum > 0.0 {
            let scale = available_after_fixed / raw_percent_sum;
            for value in &mut raw_percent {
                *value *= scale;
            }
        }
        let percent_allocated: f64 = raw_percent.iter().sum();
        for i in 0..n {
            if !is_auto[i] {
                quotas[i] += raw_percent[i];
            }
        }
        let each_auto = (available_after_fixed - percent_allocated).max(0.0) / auto_count as f64;
        for i in 0..n {
            if is_auto[i] {
                quotas[i] = each_auto;
            }
        }
    } else {
        let available_after_fixed = total - fixed_sum;
        if percent_sum > 0.0 {
            // 无 auto：百分比按权重归一化，分享扣除固定量后的所有空间。
            for i in 0..n {
                if percents[i] > 0.0 {
                    quotas[i] = available_after_fixed * (percents[i] / percent_sum);
                } else {
                    quotas[i] = fixed_raw[i];
                }
            }
        } else {
            // 纯固定尺寸：先保留固定值，剩余像素计入最后一个区域以严格铺满容器。
            for i in 0..n {
                quotas[i] = fixed_raw[i];
            }
            if let Some(last) = quotas.last_mut() {
                *last += available_after_fixed;
            }
        }
    }

    // 归一化消除浮点累加误差，再以最大余数法分配整数像素。
    let quota_sum: f64 = quotas.iter().sum();
    if quota_sum > 0.0 && total > 0.0 {
        for quota in &mut quotas {
            *quota = (*quota * total / quota_sum).max(0.0);
        }
    } else {
        quotas.fill(0.0);
    }

    let mut allocations = vec![0_i64; n];
    let mut remainders = vec![0.0_f64; n];
    let mut allocated_sum = 0_i64;
    for i in 0..n {
        let floor = quotas[i].floor().max(0.0).min(usable_i as f64) as i64;
        allocations[i] = floor;
        remainders[i] = quotas[i] - floor as f64;
        allocated_sum += floor;
    }

    let mut remaining = usable_i.saturating_sub(allocated_sum);
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        remainders[b]
            .partial_cmp(&remainders[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(&b))
    });
    let mut cursor = 0_usize;
    while remaining > 0 && !order.is_empty() {
        let index = order[cursor % order.len()];
        allocations[index] += 1;
        remaining -= 1;
        cursor += 1;
    }
    // 极端浮点误差下若出现超额，从余数最小且可减的项回收，保持总和精确。
    while remaining < 0 {
        let Some(index) = (0..n).filter(|&i| allocations[i] > 0).min_by(|&a, &b| {
            remainders[a]
                .partial_cmp(&remainders[b])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.cmp(&a))
        }) else {
            break;
        };
        allocations[index] -= 1;
        remaining += 1;
    }

    Ok(allocations)
}

#[cfg(test)]
mod tests {
    use super::{compute_zones, Direction, LayoutNode};
    use crate::layout::Rect;

    fn rects(root: &LayoutNode, area: Rect, dpi: i32, gap: i32) -> Vec<Rect> {
        compute_zones(root, area, dpi, gap)
            .unwrap()
            .into_iter()
            .map(|zone| zone.rect)
            .collect()
    }

    fn horizontal(children: Vec<(&str, LayoutNode)>) -> LayoutNode {
        LayoutNode::split(Direction::Horizontal, children)
    }

    fn vertical(children: Vec<(&str, LayoutNode)>) -> LayoutNode {
        LayoutNode::split(Direction::Vertical, children)
    }

    fn widths(rects: &[Rect]) -> Vec<i32> {
        rects.iter().map(Rect::width).collect()
    }

    fn heights(rects: &[Rect]) -> Vec<i32> {
        rects.iter().map(Rect::height).collect()
    }

    fn zone() -> LayoutNode {
        LayoutNode::zone(None)
    }

    #[test]
    fn default_percent_preset_gets_exact_pixel_remainders() {
        let root = horizontal(vec![
            ("100/2", zone()),
            ("50/3", zone()),
            ("50/3", zone()),
            ("50/3", zone()),
        ]);
        let area = Rect::new(0, 0, 1920, 1040);
        let out = rects(&root, area, 96, 0);
        assert_eq!(widths(&out), vec![960, 320, 320, 320]);
        assert_eq!(out[0].left, 0);
        assert_eq!(out[1].left, 960);
        assert_eq!(out[3].right, 1920);
        for pair in out.windows(2) {
            assert_eq!(pair[0].right, pair[1].left);
        }
    }

    #[test]
    fn uneven_rounding_has_zero_drift_and_reaches_container_end() {
        let root = horizontal(vec![("1", zone()), ("1", zone()), ("1", zone())]);
        let area = Rect::new(-17, 5, 101, 205);
        let out = rects(&root, area, 96, 0);
        assert_eq!(widths(&out), vec![40, 39, 39]);
        assert_eq!(out[0].left, -17);
        assert_eq!(out[0].right, out[1].left);
        assert_eq!(out[1].right, out[2].left);
        assert_eq!(out[2].right, 101);
        for r in &out {
            assert_eq!((r.top, r.bottom), (5, 205));
        }
    }

    #[test]
    fn percentages_normalize_when_no_auto_exists() {
        let area = Rect::new(0, 0, 1000, 500);
        let root = horizontal(vec![
            ("50", zone()),
            ("15", zone()),
            ("20", zone()),
            ("15", zone()),
        ]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![500, 150, 200, 150]);

        let root = horizontal(vec![("1", zone()), ("2", zone()), ("1", zone())]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![250, 500, 250]);

        let root = horizontal(vec![("50", zone()), ("50", zone())]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![500, 500]);
    }

    #[test]
    fn gaps_are_deducted_before_percentages_and_last_is_flush() {
        let root = horizontal(vec![("50", zone()), ("50", zone())]);
        let area = Rect::new(10, 20, 1930, 1100);
        let out = rects(&root, area, 96, 10);
        assert_eq!(widths(&out), vec![955, 955]);
        assert_eq!((out[0].left, out[0].right), (10, 965));
        assert_eq!((out[1].left, out[1].right), (975, 1930));
        assert_eq!(out[1].right, area.right);
    }

    #[test]
    fn auto_gets_remaining_space_and_percent_uses_full_usable_span() {
        let area = Rect::new(0, 0, 1000, 600);
        let root = horizontal(vec![
            ("30", zone()),
            ("20", zone()),
            ("auto", zone()),
        ]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![300, 200, 500]);

        let root = horizontal(vec![
            ("25", zone()),
            ("auto", zone()),
            ("auto", zone()),
        ]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![250, 375, 375]);
    }

    #[test]
    fn fixed_px_and_dip_are_reserved_before_percentages() {
        let area = Rect::new(0, 0, 1000, 600);
        let root = horizontal(vec![
            ("100px", zone()),
            ("50", zone()),
            ("50", zone()),
        ]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![100, 450, 450]);

        // 150% DPI：200 dip = 300 px。
        let root = horizontal(vec![
            ("200dip", zone()),
            ("50", zone()),
            ("50", zone()),
        ]);
        assert_eq!(widths(&rects(&root, area, 144, 0)), vec![300, 350, 350]);
    }

    #[test]
    fn fixed_plus_percent_plus_auto_math_is_composed() {
        let area = Rect::new(0, 0, 1000, 600);
        let root = horizontal(vec![
            ("100px", zone()),
            ("50", zone()),
            ("auto", zone()),
        ]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![100, 500, 400]);

        // 百分比和固定量超过可用空间：等比压缩百分比，auto 归零，不产生负宽。
        let root = horizontal(vec![
            ("100px", zone()),
            ("60", zone()),
            ("60", zone()),
            ("auto", zone()),
        ]);
        assert_eq!(
            widths(&rects(&root, area, 96, 0)),
            vec![100, 450, 450, 0]
        );
    }

    #[test]
    fn fixed_only_layouts_fill_the_last_zone_without_overlap() {
        let area = Rect::new(0, 0, 1000, 600);
        let root = horizontal(vec![("100px", zone()), ("200px", zone())]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![100, 900]);

        let root = horizontal(vec![("300px", zone()), ("400px", zone())]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![300, 700]);

        // 固定量之和超过容器：二者等比收缩，最终仍精确铺满。
        let root = horizontal(vec![("700px", zone()), ("800px", zone())]);
        assert_eq!(widths(&rects(&root, area, 96, 0)), vec![467, 533]);
    }

    #[test]
    fn zero_space_and_tiny_containers_never_reject_or_overflow() {
        let root = horizontal(vec![
            ("auto", zone()),
            ("50", zone()),
            ("auto", zone()),
        ]);
        let area = Rect::new(0, 0, 2, 5);
        let out = rects(&root, area, 96, 10);
        assert_eq!(widths(&out), vec![0, 0, 0]);
        assert_eq!(out.last().unwrap().right, area.right);
        assert!(out.iter().all(|r| r.width() >= 0));

        let tiny = Rect::new(0, 0, 5, 32);
        let root = horizontal(vec![("50", zone()), ("50", zone())]);
        let out = rects(&root, tiny, 96, 0);
        assert_eq!(widths(&out), vec![3, 2]); // 无最小宽度拒绝
        assert_eq!(out[1].right, tiny.right);
    }

    #[test]
    fn nested_vertical_split_uses_cross_axis_and_leaf_index() {
        let root = horizontal(vec![
            ("60", LayoutNode::zone(Some("主区"))),
            (
                "40",
                vertical(vec![("50", zone()), ("50", zone())]),
            ),
        ]);
        let area = Rect::new(100, 50, 2020, 1130);
        let out = compute_zones(&root, area, 96, 0).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].rect, Rect::new(100, 50, 1252, 1130));
        assert_eq!(out[0].label.as_deref(), Some("主区"));
        assert_eq!(out[1].rect, Rect::new(1252, 50, 2020, 590));
        assert_eq!(out[2].rect, Rect::new(1252, 590, 2020, 1130));
        assert_eq!(out.iter().map(|z| z.index).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(out[1].size_expr, "50");
        assert_eq!(out[0].size_expr, "60");
    }

    #[test]
    fn nested_gaps_and_decimal_rounding_stay_contiguous() {
        let root = horizontal(vec![
            ("1", vertical(vec![("1", zone()), ("1", zone()), ("1", zone())])),
            ("1", zone()),
            ("1", zone()),
        ]);
        let area = Rect::new(0, 0, 100, 101);
        let out = rects(&root, area, 96, 5);
        // 主轴 usable=100-5*2=90 → 30/30/30；第一列竖向 usable=101-5*2=91 → 31/30/30。
        assert_eq!(widths(&out), vec![30, 30, 30, 30, 30]);
        assert_eq!(heights(&out), vec![31, 30, 30, 101, 101]);
        assert_eq!(out[0].left, 0);
        assert_eq!(out[3].left, 35);
        assert_eq!(out[4].left, 70);
        assert_eq!(out[4].right, 100);
        assert_eq!(out[0].bottom, 31);
        assert_eq!(out[1].top, 36);
        assert_eq!(out[2].bottom, 101);
    }

    #[test]
    fn rejects_invalid_inputs_with_errors() {
        let area = Rect::new(0, 0, 800, 600);
        let root = horizontal(vec![("nonsense", zone())]);
        assert!(compute_zones(&root, area, 96, 0).is_err());
        let root = horizontal(vec![("-10", zone()), ("50", zone())]);
        assert!(compute_zones(&root, area, 96, 0).is_err());
        let root = LayoutNode::Split {
            direction: Direction::Horizontal,
            children: vec![],
        };
        assert!(compute_zones(&root, area, 96, 0).is_err());
        let root = horizontal(vec![("50", zone()), ("auto", zone())]);
        assert!(compute_zones(&root, area, 0, 0).is_err());
        assert!(compute_zones(&root, area, 96, -1).is_err());
    }

    #[test]
    fn deeply_nested_tree_flattens_in_reading_order() {
        let root = horizontal(vec![
            (
                "50",
                vertical(vec![
                    ("50", horizontal(vec![("50", zone()), ("50", zone())])),
                    ("50", zone()),
                ]),
            ),
            ("50", zone()),
        ]);
        let out = compute_zones(&root, Rect::new(0, 0, 800, 600), 96, 0).unwrap();
        assert_eq!(out.len(), 4);
        assert_eq!(out.iter().map(|z| z.index).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert_eq!(out[0].rect, Rect::new(0, 0, 200, 300));
        assert_eq!(out[1].rect, Rect::new(200, 0, 400, 300));
        assert_eq!(out[2].rect, Rect::new(0, 300, 400, 600));
        assert_eq!(out[3].rect, Rect::new(400, 0, 800, 600));
    }
}
