//! 可视化布局编辑器使用的纯 Rust 树操作与几何投影。
//!
//! 本模块不依赖任何 Win32 类型；所有修改都先验证再执行，失败时保持原树不变。

use super::expr::{parse_size, SizeSpec};
use super::tree::{allocate_lengths, Direction, LayoutNode, SplitChild};
use super::Rect;

pub type ZonePath = Vec<usize>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorZoneRect {
    pub path: ZonePath,
    pub rect: Rect,
    pub index: usize,
    pub size_expr: String,
    pub label: Option<String>,
    pub parent_direction: Option<Direction>,
    pub sibling_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorDivider {
    pub split_path: ZonePath,
    pub direction: Direction,
    pub left_index: usize,
    pub rect: Rect,
    pub container_start_px: i32,
    pub container_span_px: i32,
    pub seam_pos_px: i32,
}

const DIVIDER_HIT_HALF_DIP: f64 = 6.0;

/// 与 `compute_zones` 使用同一 `allocate_lengths`，并附带编辑所需的路径、父方向及分隔线。
pub fn compute_editor_geometry(
    root: &LayoutNode,
    area: Rect,
    dpi: i32,
    gap_px: i32,
) -> Result<(Vec<EditorZoneRect>, Vec<EditorDivider>), String> {
    if dpi <= 0 {
        return Err(format!("DPI 必须为正整数，当前为 {dpi}"));
    }
    if gap_px < 0 {
        return Err(format!("zone_gap_px 不能为负数，当前为 {gap_px}"));
    }
    let mut zones = Vec::new();
    let mut dividers = Vec::new();
    geometry_walk(
        root,
        area,
        dpi,
        gap_px,
        "100%",
        &[],
        None,
        1,
        &mut zones,
        &mut dividers,
    )?;
    Ok((zones, dividers))
}

#[allow(clippy::too_many_arguments)]
fn geometry_walk(
    node: &LayoutNode,
    container: Rect,
    dpi: i32,
    gap_px: i32,
    size_expr: &str,
    path: &[usize],
    parent_direction: Option<Direction>,
    sibling_count: usize,
    zones: &mut Vec<EditorZoneRect>,
    dividers: &mut Vec<EditorDivider>,
) -> Result<(), String> {
    match node {
        LayoutNode::Zone { label } => {
            zones.push(EditorZoneRect {
                path: path.to_vec(),
                rect: container,
                index: zones.len() + 1,
                size_expr: size_expr.to_string(),
                label: label.clone(),
                parent_direction,
                sibling_count,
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
                let spec = parse_size(&child.size)
                    .map_err(|error| format!("子节点尺寸 `{}` 无效：{error}", child.size))?;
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

            let mut child_rects = Vec::with_capacity(children.len());
            let mut cursor = i64::from(axis_start);
            for &length in &allocations {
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
                child_rects.push(rect);
                cursor = cursor
                    .saturating_add(length)
                    .saturating_add(i64::from(gap_px));
            }

            let half_band = ((DIVIDER_HIT_HALF_DIP * f64::from(dpi)) / 96.0)
                .round()
                .max(1.0) as i32;
            let container_start_px = axis_start;
            let container_span_px = span.clamp(0, i64::from(i32::MAX)) as i32;
            for left_index in 0..children.len().saturating_sub(1) {
                let (seam_pos_px, hit_rect) = match direction {
                    Direction::Horizontal => {
                        let left_end = child_rects[left_index].right;
                        let right_start = child_rects[left_index + 1].left;
                        let seam = left_end.saturating_add(right_start.saturating_sub(left_end) / 2);
                        (
                            seam,
                            Rect::new(
                                seam.saturating_sub(half_band),
                                cross_start,
                                seam.saturating_add(half_band),
                                cross_end,
                            ),
                        )
                    }
                    Direction::Vertical => {
                        let top_end = child_rects[left_index].bottom;
                        let bottom_start = child_rects[left_index + 1].top;
                        let seam = top_end.saturating_add(bottom_start.saturating_sub(top_end) / 2);
                        (
                            seam,
                            Rect::new(
                                cross_start,
                                seam.saturating_sub(half_band),
                                cross_end,
                                seam.saturating_add(half_band),
                            ),
                        )
                    }
                };
                dividers.push(EditorDivider {
                    split_path: path.to_vec(),
                    direction: *direction,
                    left_index,
                    rect: hit_rect,
                    container_start_px,
                    container_span_px,
                    seam_pos_px,
                });
            }

            for (index, (child, rect)) in children.iter().zip(child_rects).enumerate() {
                let mut child_path = path.to_vec();
                child_path.push(index);
                geometry_walk(
                    &child.node,
                    rect,
                    dpi,
                    gap_px,
                    &child.size,
                    &child_path,
                    Some(*direction),
                    children.len(),
                    zones,
                    dividers,
                )?;
            }
            Ok(())
        }
    }
}

/// 第一个叶分区的路径；空 Split 没有叶节点时返回空路径。
pub fn first_zone_path(root: &LayoutNode) -> ZonePath {
    let mut path = Vec::new();
    let mut node = root;
    loop {
        match node {
            LayoutNode::Zone { .. } => return path,
            LayoutNode::Split { children, .. } => {
                let Some(first) = children.first() else {
                    return path;
                };
                path.push(0);
                node = &first.node;
            }
        }
    }
}

fn last_zone_path(root: &LayoutNode) -> ZonePath {
    let mut path = Vec::new();
    let mut node = root;
    loop {
        match node {
            LayoutNode::Zone { .. } => return path,
            LayoutNode::Split { children, .. } => {
                let Some(last) = children.last() else {
                    return path;
                };
                path.push(children.len() - 1);
                node = &last.node;
            }
        }
    }
}

fn node_at<'a>(root: &'a LayoutNode, path: &[usize]) -> Result<&'a LayoutNode, String> {
    let mut node = root;
    for &index in path {
        node = match node {
            LayoutNode::Split { children, .. } => &children
                .get(index)
                .ok_or_else(|| format!("分区路径无效：索引 {index} 越界"))?
                .node,
            LayoutNode::Zone { .. } => return Err("分区路径无效：分区没有子节点".to_string()),
        };
    }
    Ok(node)
}

fn node_at_mut<'a>(root: &'a mut LayoutNode, path: &[usize]) -> Result<&'a mut LayoutNode, String> {
    let mut node = root;
    for &index in path {
        node = match node {
            LayoutNode::Split { children, .. } => &mut children
                .get_mut(index)
                .ok_or_else(|| format!("分区路径无效：索引 {index} 越界"))?
                .node,
            LayoutNode::Zone { .. } => return Err("分区路径无效：分区没有子节点".to_string()),
        };
    }
    Ok(node)
}

fn parent_split_mut<'a>(
    root: &'a mut LayoutNode,
    path: &[usize],
) -> Result<(&'a mut Direction, &'a mut Vec<SplitChild>, usize), String> {
    let Some((&last, prefix)) = path.split_last() else {
        return Err("根分区没有父级 Split".to_string());
    };
    let parent = node_at_mut(root, prefix)?;
    match parent {
        LayoutNode::Split {
            direction,
            children,
        } => {
            if last >= children.len() {
                return Err(format!("分区路径无效：索引 {last} 越界"));
            }
            Ok((direction, children, last))
        }
        LayoutNode::Zone { .. } => Err("分区路径无效：父节点不是 Split".to_string()),
    }
}

fn pure_percent(expr: &str) -> Option<f64> {
    match parse_size(expr).ok()? {
        SizeSpec::Percent(value) if value.is_finite() && value >= 0.0 => Some(value),
        _ => None,
    }
}

fn pure_non_negative(expr: &str) -> Option<(SizeSpec, f64)> {
    let spec = parse_size(expr).ok()?;
    let value = match spec {
        SizeSpec::Percent(v) | SizeSpec::Px(v) | SizeSpec::Dip(v) => v,
        SizeSpec::Auto => return None,
    };
    (value.is_finite() && value >= 0.0).then_some((spec, value))
}

/// 最多保留 `decimals` 位小数并去掉尾随零；整数不带小数点。
fn format_decimal(value: f64, decimals: usize) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let factor = 10_f64.powi(decimals.min(9) as i32);
    let rounded = (value * factor).round() / factor;
    if rounded.abs() < 1e-12 {
        return "0".to_string();
    }
    if (rounded - rounded.round()).abs() < 1e-9 {
        return format!("{}", rounded.round() as i64);
    }
    let mut text = format!("{rounded:.prec$}", prec = decimals.min(9));
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    text
}

fn share_formula(numerator: f64, count: usize) -> String {
    let each = numerator / count as f64;
    if (each - each.round()).abs() < 1e-9 {
        return format!("{}", each.round() as i64);
    }
    if (numerator - numerator.round()).abs() < 1e-9 {
        return format!("{}/{count}", numerator.round() as i64);
    }
    format!("{}/{count}", format_decimal(numerator, 4))
}

fn nested_share_formula(count: usize) -> String {
    if count > 0 && 100 % count == 0 {
        (100 / count).to_string()
    } else {
        format!("100/{count}")
    }
}

/// 将选中分区切成两格；同轴百分比就地等分，其余情况包成嵌套 Split。返回新格路径。
pub fn split_zone(
    root: &mut LayoutNode,
    path: &[usize],
    direction: Direction,
) -> Result<ZonePath, String> {
    if path.is_empty() {
        if !matches!(root, LayoutNode::Zone { .. }) {
            return Err("只能切分分区（Zone）节点".to_string());
        }
        let old = std::mem::replace(root, LayoutNode::zone(None));
        let half = nested_share_formula(2);
        *root = LayoutNode::Split {
            direction,
            children: vec![
                SplitChild {
                    size: half.clone(),
                    node: old,
                },
                SplitChild {
                    size: half,
                    node: LayoutNode::zone(None),
                },
            ],
        };
        return Ok(vec![1]);
    }

    let (parent_direction, children, index) = parent_split_mut(root, path)?;
    if !matches!(children[index].node, LayoutNode::Zone { .. }) {
        return Err("只能切分分区（Zone）节点".to_string());
    }
    let same_direction = *parent_direction == direction;
    let in_place_half = if same_direction {
        pure_percent(&children[index].size).map(|p| format_decimal(p / 2.0, 4))
    } else {
        None
    };
    let mut prefix = path[..path.len() - 1].to_vec();
    if let Some(half) = in_place_half {
        children[index].size = half.clone();
        children.insert(
            index + 1,
            SplitChild {
                size: half,
                node: LayoutNode::zone(None),
            },
        );
        prefix.push(index + 1);
        Ok(prefix)
    } else {
        let old = std::mem::replace(&mut children[index].node, LayoutNode::zone(None));
        children[index].node = LayoutNode::Split {
            direction,
            children: vec![
                SplitChild {
                    size: nested_share_formula(2),
                    node: old,
                },
                SplitChild {
                    size: nested_share_formula(2),
                    node: LayoutNode::zone(None),
                },
            ],
        };
        prefix.push(index);
        prefix.push(1);
        Ok(prefix)
    }
}

/// 在父 Split 中新增一格：同级均为相等百分比则整体均分，否则折半选中份额，非百分比追加 auto。
pub fn add_sibling_zone(root: &mut LayoutNode, path: &[usize]) -> Result<ZonePath, String> {
    if path.is_empty() {
        if matches!(root, LayoutNode::Zone { .. }) {
            return split_zone(root, &[], Direction::Horizontal);
        }
        return Err("只能为分区（Zone）节点添加同级".to_string());
    }
    let (_parent_direction, children, index) = parent_split_mut(root, path)?;
    if !matches!(children[index].node, LayoutNode::Zone { .. }) {
        return Err("只能为分区（Zone）节点添加同级".to_string());
    }
    let mut prefix = path[..path.len() - 1].to_vec();

    let percents: Option<Vec<f64>> = children
        .iter()
        .map(|child| pure_percent(&child.size))
        .collect();
    let all_equal = percents
        .as_ref()
        .is_some_and(|values| values.windows(2).all(|pair| (pair[0] - pair[1]).abs() < 1e-9));
    if all_equal {
        let share = share_formula(100.0, children.len() + 1);
        for child in children.iter_mut() {
            child.size = share.clone();
        }
        children.insert(
            index + 1,
            SplitChild {
                size: share,
                node: LayoutNode::zone(None),
            },
        );
        prefix.push(index + 1);
        return Ok(prefix);
    }

    if let Some(percent) = pure_percent(&children[index].size) {
        let half = format_decimal(percent / 2.0, 4);
        children[index].size = half.clone();
        children.insert(
            index + 1,
            SplitChild {
                size: half,
                node: LayoutNode::zone(None),
            },
        );
        prefix.push(index + 1);
        return Ok(prefix);
    }

    children.insert(
        index + 1,
        SplitChild {
            size: "auto".to_string(),
            node: LayoutNode::zone(None),
        },
    );
    prefix.push(index + 1);
    Ok(prefix)
}

fn count_zones(node: &LayoutNode) -> usize {
    match node {
        LayoutNode::Zone { .. } => 1,
        LayoutNode::Split { children, .. } => children.iter().map(|child| count_zones(&child.node)).sum(),
    }
}

fn transfer_removed_share(children: &mut [SplitChild], index: usize) {
    let Some(removed) = pure_percent(&children[index].size) else {
        return;
    };
    let adjacent = if index > 0 {
        index - 1
    } else if index + 1 < children.len() {
        index + 1
    } else {
        return;
    };
    let Some(other) = pure_percent(&children[adjacent].size) else {
        return;
    };
    let combined = removed + other;
    if combined.is_finite() {
        children[adjacent].size = format_decimal(combined, 4);
    }
}

fn flatten_singletons(node: &mut LayoutNode) {
    if let LayoutNode::Split { children, .. } = node {
        if children.len() == 1 {
            let sole = children.remove(0).node;
            *node = sole;
            flatten_singletons(node);
            return;
        }
        for child in children.iter_mut() {
            flatten_singletons(&mut child.node);
        }
    }
}

enum DeleteResult {
    Neighbor(Vec<usize>),
    RemoveSelf,
}

fn neighbor_after_removal(children: &[SplitChild], removed_index: usize) -> ZonePath {
    let mut path = Vec::new();
    if removed_index > 0 {
        path.push(removed_index - 1);
        path.extend(last_zone_path(&children[removed_index - 1].node));
    } else {
        path.push(0);
        path.extend(first_zone_path(&children[0].node));
    }
    path
}

fn delete_inner(node: &mut LayoutNode, path: &[usize]) -> Result<DeleteResult, String> {
    let Some((&index, rest)) = path.split_first() else {
        return Ok(DeleteResult::RemoveSelf);
    };
    let LayoutNode::Split { children, .. } = node else {
        return Err("分区路径无效：父节点不是 Split".to_string());
    };
    if index >= children.len() {
        return Err(format!("分区路径无效：索引 {index} 越界"));
    }
    if rest.is_empty() {
        if !matches!(children[index].node, LayoutNode::Zone { .. }) {
            return Err("只能删除分区（Zone）节点".to_string());
        }
        if children.len() == 1 {
            children.clear();
            return Ok(DeleteResult::RemoveSelf);
        }
        transfer_removed_share(children, index);
        children.remove(index);
        if children.len() == 1 {
            let sole = children.remove(0).node;
            *node = sole;
            flatten_singletons(node);
            return Ok(DeleteResult::Neighbor(first_zone_path(node)));
        }
        return Ok(DeleteResult::Neighbor(neighbor_after_removal(children, index)));
    }

    match delete_inner(&mut children[index].node, rest)? {
        DeleteResult::Neighbor(relative) => {
            let mut result = vec![index];
            result.extend(relative);
            Ok(DeleteResult::Neighbor(result))
        }
        DeleteResult::RemoveSelf => {
            if children.len() == 1 {
                children.clear();
                return Ok(DeleteResult::RemoveSelf);
            }
            transfer_removed_share(children, index);
            children.remove(index);
            if children.len() == 1 {
                let sole = children.remove(0).node;
                *node = sole;
                flatten_singletons(node);
                return Ok(DeleteResult::Neighbor(first_zone_path(node)));
            }
            Ok(DeleteResult::Neighbor(neighbor_after_removal(children, index)))
        }
    }
}

/// 删除非最后一个分区，尽可能把纯百分比份额转给相邻同级，并自动折叠单子 Split。
pub fn delete_zone(root: &mut LayoutNode, path: &[usize]) -> Result<ZonePath, String> {
    if count_zones(root) <= 1 {
        return Err("至少需要保留一个分区，无法删除最后一个分区".to_string());
    }
    if !matches!(node_at(root, path)?, LayoutNode::Zone { .. }) {
        return Err("只能删除分区（Zone）节点".to_string());
    }
    match delete_inner(root, path)? {
        DeleteResult::Neighbor(neighbor) => {
            flatten_singletons(root);
            if matches!(node_at(root, &neighbor), Ok(LayoutNode::Zone { .. })) {
                Ok(neighbor)
            } else {
                Ok(first_zone_path(root))
            }
        }
        DeleteResult::RemoveSelf => Err("无法删除最后一个分区".to_string()),
    }
}

/// 将选中分区所在父 Split 的全部同级设为相等份额。
pub fn equalize_siblings(root: &mut LayoutNode, path: &[usize]) -> Result<(), String> {
    if path.is_empty() {
        return Err("根分区没有同级分区可均分".to_string());
    }
    if !matches!(node_at(root, path)?, LayoutNode::Zone { .. }) {
        return Err("只能均分分区（Zone）节点的同级".to_string());
    }
    let (_direction, children, _index) = parent_split_mut(root, path)?;
    let share = nested_share_formula(children.len());
    for child in children.iter_mut() {
        child.size = share.clone();
    }
    Ok(())
}

/// 校验并设置分区尺寸公式；根分区始终铺满，不能单独设置。
pub fn set_zone_size(root: &mut LayoutNode, path: &[usize], expr: &str) -> Result<(), String> {
    let spec = parse_size(expr)?;
    let value = match spec {
        SizeSpec::Percent(v) | SizeSpec::Px(v) | SizeSpec::Dip(v) => v,
        SizeSpec::Auto => 0.0,
    };
    if value < 0.0 {
        return Err(format!("尺寸不能为负数：{expr}"));
    }
    if path.is_empty() {
        return Err("根分区铺满整个工作区，不能单独设置尺寸公式".to_string());
    }
    let (_direction, children, index) = parent_split_mut(root, path)?;
    if !matches!(children[index].node, LayoutNode::Zone { .. }) {
        return Err("只能设置分区（Zone）的尺寸公式".to_string());
    }
    children[index].size = expr.trim().to_string();
    Ok(())
}

/// 设置分区标签；空串或纯空白归一化为 `None`，首尾空白会被去除。
pub fn set_zone_label(
    root: &mut LayoutNode,
    path: &[usize],
    label: Option<String>,
) -> Result<(), String> {
    let normalized = label
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    match node_at_mut(root, path)? {
        LayoutNode::Zone { label: slot } => {
            *slot = normalized;
            Ok(())
        }
        LayoutNode::Split { .. } => Err("只能给分区（Zone）节点设置标签".to_string()),
    }
}

fn split_at_mut<'a>(root: &'a mut LayoutNode, path: &[usize]) -> Result<(&'a mut Direction, &'a mut Vec<SplitChild>), String> {
    let mut node = root;
    for &index in path {
        node = match node {
            LayoutNode::Split { children, .. } => &mut children
                .get_mut(index)
                .ok_or_else(|| format!("分隔线路径无效：索引 {index} 越界"))?
                .node,
            LayoutNode::Zone { .. } => return Err("分隔线路径无效：目标是分区而不是 Split".to_string()),
        };
    }
    match node {
        LayoutNode::Split { direction, children } => Ok((direction, children)),
        LayoutNode::Zone { .. } => Err("分隔线路径无效：目标是分区而不是 Split".to_string()),
    }
}

/// 拖动相邻分隔线：比例钳制在 [0.05, 0.95]，两侧同为百分比时按 0.5 步进分配且总和守恒。
pub fn drag_divider(
    root: &mut LayoutNode,
    split_path: &[usize],
    left_index: usize,
    ratio_in_pair: f64,
) -> Result<(), String> {
    if ratio_in_pair.is_nan() {
        return Err("拖动比例必须是有限数".to_string());
    }
    let ratio = ratio_in_pair.clamp(0.05, 0.95);
    let (_direction, children) = split_at_mut(root, split_path)?;
    if left_index + 1 >= children.len() {
        return Err("分隔线索引无效：右侧没有相邻分区".to_string());
    }
    let left_expr = children[left_index].size.clone();
    let right_expr = children[left_index + 1].size.clone();
    let left = pure_non_negative(&left_expr).ok_or_else(|| format!("无法拖动分隔线：左侧尺寸 `{left_expr}` 不是可安全分配的非负数值"))?;
    let right = pure_non_negative(&right_expr).ok_or_else(|| format!("无法拖动分隔线：右侧尺寸 `{right_expr}` 不是可安全分配的非负数值"))?;

    let (new_left, new_right, unit) = match (left.0, right.0) {
        (SizeSpec::Percent(_), SizeSpec::Percent(_)) => {
            let total = left.1 + right.1;
            let first = ((total * ratio * 2.0).round() / 2.0).clamp(0.0, total);
            let second = total - first;
            (format_decimal(first, 4), format_decimal(second, 4), "")
        }
        (SizeSpec::Px(_), SizeSpec::Px(_)) => {
            let total = left.1 + right.1;
            let first = ((total * ratio * 2.0).round() / 2.0).clamp(0.0, total);
            let second = total - first;
            (format_decimal(first, 4), format_decimal(second, 4), "px")
        }
        (SizeSpec::Dip(_), SizeSpec::Dip(_)) => {
            let total = left.1 + right.1;
            let first = ((total * ratio * 2.0).round() / 2.0).clamp(0.0, total);
            let second = total - first;
            (format_decimal(first, 4), format_decimal(second, 4), "dip")
        }
        _ => {
            return Err(format!(
                "无法拖动分隔线：相邻尺寸 `{left_expr}` 与 `{right_expr}` 不是同一种百分比或固定单位，无法安全分配"
            ));
        }
    };
    children[left_index].size = format!("{new_left}{unit}");
    children[left_index + 1].size = format!("{new_right}{unit}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tree::compute_zones;

    fn zone() -> LayoutNode {
        LayoutNode::zone(None)
    }

    fn h(children: Vec<(&str, LayoutNode)>) -> LayoutNode {
        LayoutNode::split(Direction::Horizontal, children)
    }

    fn v(children: Vec<(&str, LayoutNode)>) -> LayoutNode {
        LayoutNode::split(Direction::Vertical, children)
    }

    fn sizes(node: &LayoutNode) -> Vec<String> {
        match node {
            LayoutNode::Split { children, .. } => children.iter().map(|c| c.size.clone()).collect(),
            LayoutNode::Zone { .. } => Vec::new(),
        }
    }

    fn percent_total(exprs: &[String]) -> f64 {
        exprs
            .iter()
            .map(|expr| match parse_size(expr).unwrap() {
                SizeSpec::Percent(v) => v,
                other => panic!("expected percent, got {other:?}"),
            })
            .sum()
    }

    #[test]
    fn editor_geometry_reuses_exact_zone_allocation_and_reports_paths_and_seams() {
        let root = h(vec![
            ("60", LayoutNode::zone(Some("主区"))),
            ("40", v(vec![("50", zone()), ("50", LayoutNode::zone(Some("副区")))])),
        ]);
        let area = Rect::new(100, 50, 2020, 1130);
        let dpi = 120;
        let gap = 8;
        let (zones, dividers) = compute_editor_geometry(&root, area, dpi, gap).unwrap();
        let expected = compute_zones(&root, area, dpi, gap).unwrap();
        assert_eq!(zones.len(), expected.len());
        for (actual, want) in zones.iter().zip(&expected) {
            assert_eq!(actual.rect, want.rect);
            assert_eq!(actual.index, want.index);
            assert_eq!(actual.size_expr, want.size_expr);
            assert_eq!(actual.label, want.label);
        }
        assert_eq!(zones[0].path, vec![0]);
        assert_eq!(zones[0].parent_direction, Some(Direction::Horizontal));
        assert_eq!(zones[0].sibling_count, 2);
        assert_eq!(zones[1].path, vec![1, 0]);
        assert_eq!(zones[1].parent_direction, Some(Direction::Vertical));
        assert_eq!(zones[1].sibling_count, 2);
        assert_eq!(zones[2].path, vec![1, 1]);
        assert_eq!(zones[2].label.as_deref(), Some("副区"));
        assert_eq!(dividers.len(), 2);
        let root_divider = dividers.iter().find(|d| d.split_path.is_empty() && d.left_index == 0).unwrap();
        assert_eq!(root_divider.direction, Direction::Horizontal);
        assert_eq!(root_divider.container_start_px, 100);
        assert_eq!(root_divider.container_span_px, 1920);
        // 左列右缘 100+?、右列左缘：接缝应位于两格间隙中部，命中带覆盖接缝。
        assert_eq!(root_divider.seam_pos_px, zones[0].rect.right + gap / 2);
        assert!(root_divider.rect.contains(root_divider.seam_pos_px, area.top + 1));
        assert!(root_divider.rect.width() >= 12);
        assert!(!root_divider.rect.contains(root_divider.seam_pos_px + 20, area.top + 1));
        let inner_divider = dividers.iter().find(|d| d.split_path == vec![1] && d.left_index == 0).unwrap();
        assert_eq!(inner_divider.direction, Direction::Vertical);
    }

    #[test]
    fn editor_geometry_handles_root_zone_and_rejects_invalid_inputs() {
        let zone_root = LayoutNode::zone(Some("全屏"));
        let area = Rect::new(0, 0, 800, 600);
        let (zones, dividers) = compute_editor_geometry(&zone_root, area, 96, 0).unwrap();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].path, Vec::<usize>::new());
        assert_eq!(zones[0].size_expr, "100%");
        assert_eq!(zones[0].sibling_count, 1);
        assert_eq!(zones[0].parent_direction, None);
        assert!(dividers.is_empty());
        assert_eq!(first_zone_path(&zone_root), Vec::<usize>::new());
        assert!(compute_editor_geometry(&zone_root, area, 0, 0).is_err());
        assert!(compute_editor_geometry(&zone_root, area, 96, -1).is_err());
        let empty = LayoutNode::Split { direction: Direction::Horizontal, children: Vec::new() };
        assert!(compute_editor_geometry(&empty, area, 96, 0).is_err());
        let bad = h(vec![("bad", zone())]);
        assert!(compute_editor_geometry(&bad, area, 96, 0).is_err());
    }

    #[test]
    fn split_zone_halves_same_axis_percent_in_place_and_wraps_other_cases() {
        let mut root = h(vec![("50", LayoutNode::zone(Some("左"))), ("50", zone())]);
        let new_path = split_zone(&mut root, &[0], Direction::Horizontal).unwrap();
        assert_eq!(new_path, vec![1]);
        assert_eq!(sizes(&root), vec!["25", "25", "50"]);
        match &root {
            LayoutNode::Split { children, .. } => assert_eq!(children[0].node, LayoutNode::zone(Some("左"))),
            _ => unreachable!(),
        }
        // 异向切分：保留外层 25% 份额，内层 50/50。
        let nested = split_zone(&mut root, &[0], Direction::Vertical).unwrap();
        assert_eq!(nested, vec![0, 1]);
        assert_eq!(sizes(&root), vec!["25", "25", "50"]);
        match &root {
            LayoutNode::Split { children, .. } => {
                assert_eq!(sizes(&children[0].node), vec!["50", "50"]);
                assert!(matches!(children[0].node, LayoutNode::Split { direction: Direction::Vertical, .. }));
            }
            _ => unreachable!(),
        }
        let mut single = LayoutNode::zone(Some("唯一"));
        assert_eq!(split_zone(&mut single, &[], Direction::Horizontal).unwrap(), vec![1]);
        assert_eq!(sizes(&single), vec!["50", "50"]);
        // 根节点现在是 Split，不能再作为 Zone 切分。
        assert!(split_zone(&mut single, &[], Direction::Vertical).is_err());
    }

    #[test]
    fn add_sibling_equalizes_equal_percent_halves_unequal_and_uses_auto_for_fixed() {
        let mut equal = h(vec![("100/2", zone()), ("50", zone())]);
        let added = add_sibling_zone(&mut equal, &[0]).unwrap();
        assert_eq!(added, vec![1]);
        assert_eq!(sizes(&equal), vec!["100/3", "100/3", "100/3"]);
        let mut equal4 = h(vec![("50", zone()), ("50", zone()), ("50", zone())]);
        add_sibling_zone(&mut equal4, &[2]).unwrap();
        assert_eq!(sizes(&equal4), vec!["25", "25", "25", "25"]);

        let mut uneven = h(vec![("70", zone()), ("30", zone())]);
        assert_eq!(add_sibling_zone(&mut uneven, &[0]).unwrap(), vec![1]);
        assert_eq!(sizes(&uneven), vec!["35", "35", "30"]);

        let mut fixed = h(vec![("469px", zone()), ("313dip", zone()), ("auto", zone())]);
        assert_eq!(add_sibling_zone(&mut fixed, &[1]).unwrap(), vec![2]);
        assert_eq!(sizes(&fixed), vec!["469px", "313dip", "auto", "auto"]);

        let mut root = LayoutNode::zone(Some("唯一"));
        assert_eq!(add_sibling_zone(&mut root, &[]).unwrap(), vec![1]);
        assert_eq!(sizes(&root), vec!["50", "50"]);
        match &root {
            LayoutNode::Split { direction, children } => {
                assert_eq!(*direction, Direction::Horizontal);
                assert_eq!(children[0].node, LayoutNode::zone(Some("唯一")));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn delete_zone_transfers_share_flattens_and_returns_valid_neighbor() {
        let mut root = h(vec![("30", LayoutNode::zone(Some("甲"))), ("30", zone()), ("40", zone())]);
        let neighbor = delete_zone(&mut root, &[1]).unwrap();
        assert_eq!(neighbor, vec![0]);
        assert_eq!(sizes(&root), vec!["60", "40"]);
        let computed = compute_zones(&root, Rect::new(0, 0, 1000, 500), 96, 0).unwrap();
        assert_eq!(computed.iter().map(|z| z.rect.width()).collect::<Vec<_>>(), vec![600, 400]);

        let mut pair = h(vec![("50", zone()), ("50", LayoutNode::zone(Some("保留")))]);
        assert_eq!(delete_zone(&mut pair, &[0]).unwrap(), Vec::<usize>::new());
        assert_eq!(pair, LayoutNode::zone(Some("保留")));
        let err = delete_zone(&mut pair, &[]).unwrap_err();
        assert!(err.contains("最后") && err.contains("分区"), "{err}");
        assert_eq!(pair, LayoutNode::zone(Some("保留")));

        // 删除带嵌套子树的同级：份额转给相邻 Split，选中其最后一个叶；根折叠为垂直 Split。
        let mut nested = h(vec![("50", LayoutNode::zone(Some("左"))), ("50", v(vec![("50", zone()), ("50", LayoutNode::zone(Some("右下")))]))]);
        let neighbor = delete_zone(&mut nested, &[0]).unwrap();
        assert!(matches!(node_at(&nested, &neighbor).unwrap(), LayoutNode::Zone { .. }));
        assert_eq!(sizes(&nested), vec!["50", "50"]);
        assert!(matches!(nested, LayoutNode::Split { direction: Direction::Vertical, .. }));
        let rightmost = delete_zone(&mut nested, &[1]).unwrap();
        assert_eq!(rightmost, Vec::<usize>::new());
        assert_eq!(nested, LayoutNode::zone(None));

        // 固定尺寸不能求和时保留相邻原样，仍能安全删除。
        let mut fixed = h(vec![("469px", zone()), ("313dip", zone()), ("auto", zone())]);
        assert_eq!(delete_zone(&mut fixed, &[0]).unwrap(), vec![0]);
        assert_eq!(sizes(&fixed), vec!["313dip", "auto"]);
    }

    #[test]
    fn delete_zone_handles_degenerate_single_child_wrappers_without_empty_splits() {
        let mut wrapped = h(vec![("50", zone()), ("50", v(vec![("100", LayoutNode::zone(Some("唯一子")))]))]);
        let neighbor = delete_zone(&mut wrapped, &[1, 0]).unwrap();
        assert_eq!(wrapped, LayoutNode::zone(None));
        assert_eq!(neighbor, Vec::<usize>::new());

        let mut wrapped = h(vec![("50", zone()), ("50", v(vec![("100", LayoutNode::zone(Some("唯一子")))]))]);
        let neighbor = delete_zone(&mut wrapped, &[0]).unwrap();
        assert_eq!(wrapped, LayoutNode::zone(Some("唯一子")));
        assert_eq!(neighbor, Vec::<usize>::new());
    }

    #[test]
    fn equalize_siblings_sets_exact_or_fraction_formulas_and_rejects_root_zone() {
        let mut root = h(vec![("70", zone()), ("20", zone()), ("10", zone())]);
        equalize_siblings(&mut root, &[1]).unwrap();
        assert_eq!(sizes(&root), vec!["100/3", "100/3", "100/3"]);
        let mut root4 = h(vec![("1px", zone()), ("auto", zone()), ("70", zone()), ("30", zone())]);
        equalize_siblings(&mut root4, &[3]).unwrap();
        assert_eq!(sizes(&root4), vec!["25", "25", "25", "25"]);
        let mut single = LayoutNode::zone(None);
        let err = equalize_siblings(&mut single, &[]).unwrap_err();
        assert!(err.contains("根分区"), "{err}");
        assert_eq!(single, LayoutNode::zone(None));
        assert!(equalize_siblings(&mut root4, &[9]).is_err());
    }

    #[test]
    fn set_zone_size_and_label_validate_and_normalize_without_partial_mutation() {
        let mut root = h(vec![("50", zone()), ("50", zone())]);
        set_zone_size(&mut root, &[0], " 313dip ").unwrap();
        set_zone_size(&mut root, &[1], "auto").unwrap();
        assert_eq!(sizes(&root), vec!["313dip", "auto"]);
        let before = root.clone();
        let err = set_zone_size(&mut root, &[0], "1/0").unwrap_err();
        assert!(err.contains("除数"), "{err}");
        assert_eq!(root, before);
        assert!(set_zone_size(&mut root, &[], "50").unwrap_err().contains("根分区"));
        assert!(set_zone_size(&mut root, &[0], "-1").is_err());
        assert_eq!(root, before);

        set_zone_label(&mut root, &[0], Some("  工作区  ".to_string())).unwrap();
        set_zone_label(&mut root, &[1], Some("   ".to_string())).unwrap();
        match &root {
            LayoutNode::Split { children, .. } => {
                assert_eq!(children[0].node, LayoutNode::zone(Some("工作区")));
                assert_eq!(children[1].node, LayoutNode::zone(None));
            }
            _ => unreachable!(),
        }
        let mut root_zone = LayoutNode::zone(None);
        set_zone_label(&mut root_zone, &[], Some("全屏".to_string())).unwrap();
        assert_eq!(root_zone, LayoutNode::zone(Some("全屏")));
        assert!(set_zone_label(&mut root, &[0, 9], Some("x".to_string())).is_err());
    }

    #[test]
    fn drag_divider_clamps_rounds_half_steps_and_preserves_pair_total() {
        let mut root = h(vec![("50", zone()), ("50", zone()), ("20", zone())]);
        drag_divider(&mut root, &[], 0, 0.123).unwrap();
        assert_eq!(sizes(&root), vec!["12.5", "87.5", "20"]);
        let out = sizes(&root);
        assert!((percent_total(&out[..2]) - 100.0).abs() < 1e-9);

        drag_divider(&mut root, &[], 0, 0.0).unwrap();
        assert_eq!(sizes(&root), vec!["5", "95", "20"]);
        drag_divider(&mut root, &[], 0, 4.0).unwrap();
        assert_eq!(sizes(&root), vec!["95", "5", "20"]);
        drag_divider(&mut root, &[], 0, 0.37).unwrap();
        assert_eq!(sizes(&root), vec!["37", "63", "20"]);
        assert_eq!(percent_total(&sizes(&root)[..2]), 100.0);
        assert!(drag_divider(&mut root, &[], 1, f64::NAN).is_err());
        assert!(drag_divider(&mut root, &[], 2, 0.5).is_err());
    }

    #[test]
    fn drag_divider_handles_nested_splits_and_same_unit_fixed_sizes() {
        let mut root = h(vec![("60", v(vec![("30", zone()), ("30", LayoutNode::zone(Some("下")))]))]);
        drag_divider(&mut root, &[0], 0, 0.2).unwrap();
        match &root {
            LayoutNode::Split { children, .. } => assert_eq!(sizes(&children[0].node), vec!["12", "48"]),
            _ => unreachable!(),
        }
        let mut px = h(vec![("300px", zone()), ("100px", zone())]);
        drag_divider(&mut px, &[], 0, 0.7).unwrap();
        assert_eq!(sizes(&px), vec!["280px", "120px"]);
        let mut dip = h(vec![("100dip", zone()), ("100dip", zone())]);
        drag_divider(&mut dip, &[], 0, 0.333).unwrap();
        assert_eq!(sizes(&dip), vec!["66.5dip", "133.5dip"]);
    }

    #[test]
    fn drag_divider_rejects_unsafe_mixed_units_and_bad_paths() {
        for mut root in [
            h(vec![("auto", zone()), ("50", zone())]),
            h(vec![("100px", zone()), ("50", zone())]),
            h(vec![("100dip", zone()), ("100px", zone())]),
            h(vec![("50", zone()), ("auto", zone())]),
        ] {
            let before = root.clone();
            let err = drag_divider(&mut root, &[], 0, 0.5).unwrap_err();
            assert!(err.contains("无法拖动"), "{err}");
            assert_eq!(root, before);
        }
        let mut root = LayoutNode::zone(None);
        assert!(drag_divider(&mut root, &[], 0, 0.5).is_err());
        assert!(drag_divider(&mut root, &[0], 0, 0.5).is_err());
    }
}
