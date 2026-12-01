//! Keep layout engine selection independent of cached SVGs and GPUI windows.
use mermaid_rs_renderer::{
    DiagramKind, LayoutConfig, Theme, compute_layout,
    ir::{Direction, EdgeStyleOverride, Graph, Node, NodeShape},
    layout::{EdgeLayout, Layout, NodeLayout, TextBlock},
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod feedback;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Native,
    Elk,
}

pub(crate) fn layout(
    graph: &Graph,
    theme: &Theme,
    config: &LayoutConfig,
    init: Option<&Value>,
) -> (Layout, Backend) {
    let requested = init
        .and_then(|init| init.pointer("/flowchart/defaultRenderer"))
        .and_then(Value::as_str);
    // Composite states and attached notes have additional geometry positioned
    // by the native state layout. Only route standalone states through ELK.
    let use_elk = match graph.kind {
        DiagramKind::Flowchart => {
            !matches!(requested, Some("dagre" | "dagre-d3" | "dagre-wrapper"))
        }
        DiagramKind::State => graph.subgraphs.is_empty() && graph.state_notes.is_empty(),
        _ => false,
    };
    if use_elk {
        // Each worker owns its ELK graph and registries. No global engine lock
        // serializes the five shared diagram slots, and user input is JSON data.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            elk_layout(graph, theme, config, init)
        }));
        if let Ok(Ok(layout)) = result {
            return (layout, Backend::Elk);
        }
    }
    // Preserve rendering for unsupported kinds and layouts the port cannot handle.
    (compute_layout(graph, theme, config), Backend::Native)
}

fn elk_layout(
    graph: &Graph,
    theme: &Theme,
    config: &LayoutConfig,
    init: Option<&Value>,
) -> Result<Layout, String> {
    // Removing edges avoids the expensive native routing/label-placement passes.
    // Its node sizing still supplies the existing wrapping, shapes, styles, links
    // and group headers, so adopting ELK does not invent another text measurer.
    let mut seed = graph.clone();
    seed.edges.clear();
    for node in seed
        .nodes
        .values_mut()
        .filter(|node| node.shape == NodeShape::Diamond || graph.kind == DiagramKind::State)
    {
        if let Some(offset) = balanced_label_break(&node.label) {
            node.label.insert(offset, '\n');
        }
    }
    let mut layout = compute_layout(&seed, theme, config);
    let groups = layout.subgraphs.len();
    let use_polylines = graph.subgraphs.is_empty() && graph.kind == DiagramKind::Flowchart;
    let parents = (0..groups)
        .map(|index| {
            let nodes = &layout.subgraphs[index].nodes;
            (0..groups)
                .filter(|parent| {
                    *parent != index
                        && layout.subgraphs[*parent].nodes.len() > nodes.len()
                        && !nodes.is_empty()
                        && nodes
                            .iter()
                            .all(|node| layout.subgraphs[*parent].nodes.contains(node))
                })
                .min_by_key(|parent| layout.subgraphs[*parent].nodes.len())
        })
        .collect::<Vec<_>>();
    let mut aliases = HashMap::new();
    for group in &graph.subgraphs {
        if let Some(id) = &group.id
            && let Some(index) = layout
                .subgraphs
                .iter()
                .position(|seed| seed.label == group.label && seed.nodes == group.nodes)
        {
            aliases.insert(id.clone(), index);
        }
    }
    let mut nodes = layout
        .nodes
        .keys()
        .filter(|id| !aliases.contains_key(*id))
        .cloned()
        .collect::<Vec<_>>();
    nodes.sort_by_key(|id| graph.node_order.get(id).copied().unwrap_or(usize::MAX));
    let flat_top_down = groups == 0 && graph.direction == Direction::TopDown;
    let force_node_order = init
        .and_then(|init| init.pointer("/elk/forceNodeModelOrder"))
        .and_then(Value::as_bool);
    let feedback_on_right = flat_top_down
        && force_node_order != Some(false)
        && nodes
            .first()
            .is_some_and(|entry| is_shared_feedback_entry(graph, entry));
    if feedback_on_right {
        // Rotation mirrors the transverse axis. Reverse the model order there
        // to read branches left to right while keeping the original DFS entry.
        nodes[1..].reverse();
    }
    let ids = nodes
        .iter()
        .enumerate()
        .map(|(index, id)| (id.clone(), format!("n{index}")))
        .chain(
            aliases
                .iter()
                .map(|(id, index)| (id.clone(), format!("g{index}"))),
        )
        .collect::<HashMap<_, _>>();
    let owners = nodes
        .iter()
        .map(|id| {
            (
                id.clone(),
                (0..groups)
                    .filter(|group| layout.subgraphs[*group].nodes.contains(id))
                    .min_by_key(|group| layout.subgraphs[*group].nodes.len()),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut options = json!({
        "elk.algorithm": "layered", "elk.direction": direction_name(graph.direction),
        "elk.hierarchyHandling": "INCLUDE_CHILDREN",
        "elk.edgeRouting": if use_polylines { "POLYLINE" } else { "ORTHOGONAL" },
        // Follow directed paths from source nodes before breaking cycles. The
        // greedy default can reverse a main-process edge just because its end
        // has many outgoing branches, placing a late decision above the start.
        // DFS preserves acyclic dependencies even when declarations are reordered.
        "elk.layered.cycleBreaking.strategy": "DEPTH_FIRST",
        "elk.layered.feedbackEdges": true,
        "elk.layered.considerModelOrder.strategy": "NODES_AND_EDGES",
        "elk.spacing.nodeNode": config.node_spacing,
        "elk.layered.spacing.nodeNodeBetweenLayers": config.rank_spacing,
        "elk.padding": "[top=24,left=24,bottom=24,right=24]",
        "elk.randomSeed": 1
    });
    if flat_top_down {
        // Layer from the source so siblings are placed near their common parent
        // even when one of their paths to a merge is shorter than the others.
        options["elk.layered.layering.strategy"] = json!("LONGEST_PATH_SOURCE");
    }
    if graph.kind == DiagramKind::State {
        // ELK inserts a layer for transition labels. Leave a small gutter on
        // each side of this layer so a long sequence still fits the document.
        options["elk.layered.spacing.nodeNodeBetweenLayers"] = json!(18.0);
        options["elk.spacing.nodeNode"] = json!(24.0);
    }
    if feedback_on_right {
        options["elk.layered.directionCongruency"] = json!("ROTATION");
    }
    if let Some(strategy) = init
        .and_then(|init| init.pointer("/elk/nodePlacementStrategy"))
        .and_then(Value::as_str)
        && matches!(
            strategy,
            "SIMPLE" | "NETWORK_SIMPLEX" | "BRANDES_KOEPF" | "LINEAR_SEGMENTS"
        )
    {
        options["elk.layered.nodePlacement.strategy"] = json!(strategy);
    }
    if let Some(force) = force_node_order.or(feedback_on_right.then_some(true)) {
        options["elk.layered.crossingMinimization.forceNodeModelOrder"] = json!(force);
    }
    let group_options = layout
        .subgraphs
        .iter()
        .map(|group| {
            let mut options = options.clone();
            options["elk.padding"] = json!(format!(
                "[top={},left=30,bottom=30,right=30]",
                group.label_block.height + 30.0
            ));
            options["elk.nodeSize.minimum"] = json!(format!(
                "({},{})",
                group.label_block.width + 60.0,
                group.label_block.height + 60.0
            ));
            options["elk.nodeSize.constraints"] = json!("MINIMUM_SIZE");
            let direction = graph
                .subgraphs
                .iter()
                .find(|source| source.label == group.label && source.nodes == group.nodes)
                .and_then(|source| source.direction);
            // Mermaid ignores a subgraph direction when one of its members is
            // connected outside. Group-to-group links do not cross that boundary.
            let crosses_boundary = graph
                .edges
                .iter()
                .any(|edge| group.nodes.contains(&edge.from) != group.nodes.contains(&edge.to));
            if let Some(direction) = direction
                && !crosses_boundary
            {
                options["elk.direction"] = json!(direction_name(direction));
                // Merged layered hierarchies inherit the root direction. Lay
                // out this isolated group separately to preserve its override.
                options["elk.hierarchyHandling"] = json!("SEPARATE_CHILDREN");
            }
            options
        })
        .collect::<Vec<_>>();
    fn children(
        parent: Option<usize>,
        layout: &Layout,
        nodes: &[String],
        owners: &HashMap<String, Option<usize>>,
        parents: &[Option<usize>],
        ids: &HashMap<String, String>,
        group_options: &[Value],
    ) -> Vec<Value> {
        let mut result = nodes
            .iter()
            .filter(|id| owners[*id] == parent)
            .map(|id| {
                let node = &layout.nodes[id];
                json!({ "id": ids[id], "width": node.width, "height": node.height,
                    "layoutOptions": {"elk.nodeSize.constraints": "[]"} })
            })
            .collect::<Vec<_>>();
        for (index, _) in parents
            .iter()
            .enumerate()
            .filter(|(_, owner)| **owner == parent)
        {
            result.push(
                json!({"id": format!("g{index}"), "layoutOptions": group_options[index],
                "children": children(Some(index), layout, nodes, owners, parents, ids, group_options)}),
            );
        }
        result
    }
    let label_blocks = edge_labels(graph, theme, config);
    let mut edge_layouts = Vec::new();
    let mut edges = Vec::new();
    for (index, edge) in graph.edges.iter().enumerate() {
        let mut labels = Vec::new();
        for (name, placement, text) in [
            ("center", "CENTER", &edge.label),
            ("start", "TAIL", &edge.start_label),
            ("end", "HEAD", &edge.end_label),
        ] {
            if let Some(text) = text {
                let block = &label_blocks[text];
                labels.push(json!({"id": name, "text": text, "width": block.width + 8.0, "height": block.height + 8.0,
                    "layoutOptions": {
                        "elk.edgeLabels.placement": placement,
                        "elk.edgeLabels.inline": groups == 0 && name == "center"
                    }}));
            }
        }
        let from = ids.get(&edge.from).ok_or("missing ELK source")?;
        let to = ids.get(&edge.to).ok_or("missing ELK target")?;
        edges.push(json!({"id": format!("e{index}"), "sources": [from], "targets": [to], "labels": labels}));
        let mut style = graph.edge_style_default.clone().unwrap_or_default();
        if let Some(overrides) = graph.edge_styles.get(&index) {
            merge_edge_style(&mut style, overrides);
        }
        edge_layouts.push(EdgeLayout {
            from: edge.from.clone(),
            to: edge.to.clone(),
            label: edge.label.as_ref().map(|text| label_blocks[text].clone()),
            start_label: edge
                .start_label
                .as_ref()
                .map(|text| label_blocks[text].clone()),
            end_label: edge
                .end_label
                .as_ref()
                .map(|text| label_blocks[text].clone()),
            label_anchor: None,
            start_label_anchor: None,
            end_label_anchor: None,
            points: Vec::new(),
            directed: edge.directed,
            arrow_start: edge.arrow_start,
            arrow_end: edge.arrow_end,
            arrow_start_kind: edge.arrow_start_kind,
            arrow_end_kind: edge.arrow_end_kind,
            start_decoration: edge.start_decoration,
            end_decoration: edge.end_decoration,
            style: edge.style,
            override_style: style,
        });
    }
    let input = json!({"id": "root", "layoutOptions": options,
        "children": children(None, &layout, &nodes, &owners, &parents, &ids, &group_options), "edges": edges});
    let output = elkrs::create_elk().layout_json(&input.to_string())?;
    layout.edges = edge_layouts;
    let mut seen = HashSet::new();
    apply_output(&output, (0.0, 0.0), &nodes, &mut layout, &mut seen)?;
    if seen.len() != nodes.len() + groups
        || layout.edges.iter().any(|edge| {
            edge.points.len() < 2 || (edge.label.is_some() && edge.label_anchor.is_none())
        })
    {
        return Err("incomplete ELK layout".into());
    }
    for (id, index) in aliases {
        if let Some(node) = layout.nodes.get_mut(&id) {
            let group = &layout.subgraphs[index];
            node.x = group.x;
            node.y = group.y;
            node.width = group.width;
            node.height = group.height;
            node.hidden = true;
            node.anchor_subgraph = Some(index);
        }
    }
    for edge in &mut layout.edges {
        if let Some(node) = layout.nodes.get(&edge.from) {
            edge.points[0] = clip_endpoint(node, edge.points[0]);
        }
        if let Some(node) = layout.nodes.get(&edge.to) {
            let last = edge.points.len() - 1;
            edge.points[last] = clip_endpoint(node, edge.points[last]);
        }
    }
    layout.width = number(&output, "width")?;
    layout.height = number(&output, "height")?;
    if use_polylines && feedback_on_right {
        feedback::straighten_feedback_routes(&mut layout, &nodes[0]);
    }
    Ok(layout)
}

fn balanced_label_break(label: &str) -> Option<usize> {
    let width = label.width();
    // Apply the balanced break only to plain labels with wide characters.
    // Explicit line breaks, markup, and proportional Latin text keep their existing layout.
    if width <= 24
        || label.contains(['\n', '\r', '\\', '<', '>', '&', '`', '*', '_', '$'])
        || !label.chars().any(|ch| ch.width() == Some(2))
    {
        return None;
    }
    let mut previous = 0;
    let mut left = 0;
    unicode_linebreak::linebreaks(label)
        .take_while(|&(offset, _)| offset < label.len())
        .map(|(offset, _)| {
            left += label[previous..offset].width();
            previous = offset;
            (offset, width.abs_diff(left * 2))
        })
        .min_by_key(|&(_, imbalance)| imbalance)
        .map(|(offset, _)| offset)
}

fn is_shared_feedback_entry(graph: &Graph, entry: &str) -> bool {
    if !graph
        .edges
        .iter()
        .any(|edge| edge.to == entry && edge.from != entry)
    {
        return false;
    }
    let mut successors = HashMap::<&str, Vec<&str>>::new();
    for edge in &graph.edges {
        successors.entry(&edge.from).or_default().push(&edge.to);
    }
    let mut visited = HashSet::new();
    let mut pending = vec![entry];
    while let Some(node) = pending.pop() {
        if visited.insert(node)
            && let Some(targets) = successors.get(node)
        {
            pending.extend(targets);
        }
    }
    // A single entry still starts the same DFS after reversing the other nodes.
    visited.len() == graph.nodes.len()
}

fn clip_endpoint(node: &NodeLayout, point: (f32, f32)) -> (f32, f32) {
    // ELK routes to bounding rectangles. Project only the terminal point onto
    // the painted convex outline so multi-port arrows do not float beside a
    // diamond, circle, rounded box or database cylinder.
    let (hw, hh) = (node.width / 2.0, node.height / 2.0);
    let (cx, cy) = (node.x + hw, node.y + hh);
    let (dx, dy) = (point.0 - cx, point.1 - cy);
    let inside = |t: f32| {
        let (x, y) = (dx * t, dy * t);
        let (nx, ny) = (x / hw, y / hh);
        match node.shape {
            NodeShape::Diamond => nx.abs() + ny.abs() <= 1.0,
            NodeShape::Circle | NodeShape::DoubleCircle => nx * nx + ny * ny <= 1.0,
            NodeShape::Hexagon => nx.abs() + ny.abs() / 2.0 <= 1.0,
            NodeShape::Parallelogram => {
                nx >= -1.0 + 0.18 * (1.0 - ny) && nx <= 1.0 - 0.18 * (1.0 + ny)
            }
            NodeShape::ParallelogramAlt => {
                -nx >= -1.0 + 0.18 * (1.0 - ny) && -nx <= 1.0 - 0.18 * (1.0 + ny)
            }
            NodeShape::Trapezoid => nx.abs() <= 0.82 + 0.18 * ny,
            NodeShape::TrapezoidAlt => nx.abs() <= 0.82 - 0.18 * ny,
            NodeShape::Asymmetric => nx <= 1.0 - 0.44 * ny.abs(),
            NodeShape::Cylinder => {
                let radius = (node.height * 0.12).clamp(6.0, 14.0);
                let cap = (y.abs() - (hh - radius)).max(0.0) / radius;
                nx * nx + cap * cap <= 1.0
            }
            NodeShape::RoundRect | NodeShape::Stadium => {
                let radius = if node.shape == NodeShape::Stadium {
                    hh.min(hw)
                } else {
                    10.0_f32.min(hh).min(hw)
                };
                let x = (x.abs() - hw + radius).max(0.0);
                let y = (y.abs() - hh + radius).max(0.0);
                x * x + y * y <= radius * radius
            }
            _ => true,
        }
    };
    if inside(1.0) {
        return point;
    }
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..24 {
        let middle = (low + high) / 2.0;
        if inside(middle) {
            low = middle;
        } else {
            high = middle;
        }
    }
    (cx + dx * low, cy + dy * low)
}

fn direction_name(direction: Direction) -> &'static str {
    match direction {
        Direction::LeftRight => "RIGHT",
        Direction::RightLeft => "LEFT",
        Direction::TopDown => "DOWN",
        Direction::BottomTop => "UP",
    }
}

fn edge_labels(graph: &Graph, theme: &Theme, config: &LayoutConfig) -> HashMap<String, TextBlock> {
    let mut seed = graph.clone();
    seed.nodes.clear();
    seed.node_order.clear();
    seed.subgraphs.clear();
    seed.edges.clear();
    seed.node_styles.clear();
    seed.node_classes.clear();
    seed.node_links.clear();
    let mut labels = HashMap::new();
    for text in graph
        .edges
        .iter()
        .flat_map(|edge| [&edge.label, &edge.start_label, &edge.end_label])
        .flatten()
    {
        if !labels.contains_key(text) {
            let id = format!("label{}", labels.len());
            let mut label = text.clone();
            if graph.kind == DiagramKind::State
                && let Some(offset) = balanced_label_break(text)
            {
                label.insert(offset, '\n');
            }
            seed.nodes.insert(
                id.clone(),
                Node {
                    id: id.clone(),
                    label,
                    shape: NodeShape::Rectangle,
                    value: None,
                    icon: None,
                },
            );
            labels.insert(text.clone(), id);
        }
    }
    if labels.is_empty() {
        return HashMap::new();
    }
    let layout = compute_layout(&seed, theme, config);
    labels
        .into_iter()
        .map(|(text, id)| (text, layout.nodes[&id].label.clone()))
        .collect()
}

fn number(value: &Value, key: &str) -> Result<f32, String> {
    let result = value[key]
        .as_f64()
        .ok_or_else(|| format!("missing ELK {key}"))? as f32;
    if !result.is_finite() || result.abs() > 128_000.0 {
        return Err("invalid ELK coordinate".into());
    }
    Ok(result)
}

fn apply_output(
    value: &Value,
    origin: (f32, f32),
    nodes: &[String],
    layout: &mut Layout,
    seen: &mut HashSet<String>,
) -> Result<(), String> {
    if let Some(children) = value["children"].as_array() {
        for child in children {
            let id = child["id"].as_str().ok_or("missing ELK node id")?;
            let x = origin.0 + number(child, "x")?;
            let y = origin.1 + number(child, "y")?;
            let width = number(child, "width")?;
            let height = number(child, "height")?;
            if width <= 0.0 || height <= 0.0 || !seen.insert(id.to_owned()) {
                return Err("invalid ELK box".into());
            }
            if let Some(index) = id.strip_prefix('n').and_then(|id| id.parse::<usize>().ok()) {
                let node = layout
                    .nodes
                    .get_mut(nodes.get(index).ok_or("unknown ELK node")?)
                    .ok_or("missing seed node")?;
                node.x = x;
                node.y = y;
            } else if let Some(index) = id.strip_prefix('g').and_then(|id| id.parse::<usize>().ok())
            {
                let group = layout.subgraphs.get_mut(index).ok_or("unknown ELK group")?;
                group.x = x;
                group.y = y;
                group.width = width;
                group.height = height;
            } else {
                return Err("unknown ELK node id".into());
            }
            apply_output(child, (x, y), nodes, layout, seen)?;
        }
    }
    if let Some(edges) = value["edges"].as_array() {
        for edge in edges {
            let index = edge["id"]
                .as_str()
                .and_then(|id| id.strip_prefix('e'))
                .and_then(|id| id.parse::<usize>().ok())
                .ok_or("invalid ELK edge id")?;
            let target = layout.edges.get_mut(index).ok_or("unknown ELK edge")?;
            for section in edge["sections"].as_array().ok_or("missing ELK sections")? {
                let points = std::iter::once(&section["startPoint"])
                    .chain(section["bendPoints"].as_array().into_iter().flatten())
                    .chain(std::iter::once(&section["endPoint"]));
                for point in points {
                    let point = (
                        origin.0 + number(point, "x")?,
                        origin.1 + number(point, "y")?,
                    );
                    if target.points.last() != Some(&point) {
                        target.points.push(point);
                    }
                }
            }
            if let Some(labels) = edge["labels"].as_array() {
                for label in labels {
                    let anchor = Some((
                        origin.0 + number(label, "x")? + number(label, "width")? / 2.0,
                        origin.1 + number(label, "y")? + number(label, "height")? / 2.0,
                    ));
                    match label["id"].as_str() {
                        Some("center") => target.label_anchor = anchor,
                        Some("start") => target.start_label_anchor = anchor,
                        Some("end") => target.end_label_anchor = anchor,
                        _ => return Err("unknown ELK label".into()),
                    }
                }
            }
        }
    }
    Ok(())
}

fn merge_edge_style(style: &mut EdgeStyleOverride, overrides: &EdgeStyleOverride) {
    if overrides.stroke.is_some() {
        style.stroke = overrides.stroke.clone();
    }
    if overrides.stroke_width.is_some() {
        style.stroke_width = overrides.stroke_width;
    }
    if overrides.dasharray.is_some() {
        style.dasharray = overrides.dasharray.clone();
    }
    if overrides.label_color.is_some() {
        style.label_color = overrides.label_color.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mermaid_rs_renderer::parse_mermaid_strict;

    fn crosses_node(segment: &[(f32, f32)], node: &NodeLayout) -> bool {
        feedback::crosses_bounds(
            segment,
            [
                (node.x + 0.01, node.y + 0.01),
                (node.x + node.width - 0.01, node.y + node.height - 0.01),
            ],
        )
    }

    #[test]
    fn complaint_state_labels_clear_each_other_and_every_state() {
        let source = include_str!("../../../fixtures/diagrams/complaint-states.mmd");
        let parsed = crate::mermaid_parse::parse(source).unwrap();
        let (output, _) = layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        );
        assert_eq!(output.nodes.len(), 18);
        assert_eq!(output.edges.len(), 23);
        assert_eq!(output.nodes["__start_root__"].shape, NodeShape::Circle);
        assert_eq!(output.nodes["__end_root__"].shape, NodeShape::DoubleCircle);
        for (id, node) in &output.nodes {
            assert_eq!(node.label.lines.concat(), parsed.graph.nodes[id].label);
        }
        let mut boxes: Vec<_> = output
            .nodes
            .values()
            .map(|node| {
                (
                    node.id.clone(),
                    node.x,
                    node.y,
                    node.x + node.width,
                    node.y + node.height,
                )
            })
            .collect();
        for (source, edge) in parsed.graph.edges.iter().zip(&output.edges) {
            let Some(text) = &source.label else { continue };
            let block = edge.label.as_ref().unwrap();
            assert_eq!(block.lines.concat(), *text);
            let (x, y) = edge.label_anchor.unwrap();
            let (w, h) = (block.width / 2.0 + 2.0, block.height / 2.0 + 2.0);
            for (other, left, top, right, bottom) in &boxes {
                assert!(
                    x + w <= *left || x - w >= *right || y + h <= *top || y - h >= *bottom,
                    "{text} overlaps {other}"
                );
            }
            boxes.push((text.clone(), x - w, y - h, x + w, y + h));
        }
        for edge in &output.edges {
            for node in output
                .nodes
                .values()
                .filter(|node| node.id != edge.from && node.id != edge.to)
            {
                assert!(
                    edge.points
                        .windows(2)
                        .all(|segment| !crosses_node(segment, node)),
                    "{} -> {} crosses {}",
                    edge.from,
                    edge.to,
                    node.id
                );
            }
        }
    }

    #[test]
    fn state_layout_keeps_notes_composites_and_explicit_direction() {
        let theme = Theme::modern();
        let config = LayoutConfig::default();
        for source in [
            "stateDiagram-v2\n[*] --> Active\nnote right of Active: Running",
            "stateDiagram-v2\nstate Active {\n[*] --> Waiting\nWaiting --> [*]\n}\n[*] --> Active",
        ] {
            let parsed = parse_mermaid_strict(source).unwrap();
            assert_eq!(
                layout(&parsed.graph, &theme, &config, None).1,
                Backend::Native
            );
        }
        let parsed = parse_mermaid_strict(
            "stateDiagram-v2\ndirection LR\nA --> A : retry\nA --> B : finish",
        )
        .unwrap();
        let (output, _) = layout(&parsed.graph, &theme, &config, None);
        assert!(output.nodes["A"].x < output.nodes["B"].x);
        assert!(
            output
                .edges
                .iter()
                .all(|edge| edge.label_anchor.is_some() && edge.points.len() >= 2)
        );
    }

    #[test]
    fn market_workflow_reads_top_to_bottom_and_left_to_right() {
        let source = include_str!("../../../fixtures/diagrams/market-violation-workflow.mmd");
        let parsed = crate::mermaid_parse::parse(source).unwrap();
        let (output, backend) = layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        );
        assert_eq!(backend, Backend::Elk);
        assert_eq!(output.nodes.len(), 12);
        assert_eq!(output.edges.len(), 15);
        let x = |id: &str| output.nodes[id].x + output.nodes[id].width / 2.0;
        let y = |id: &str| output.nodes[id].y;
        for row in [
            &["active", "passive"][..],
            &["renew", "monitor", "complaint"][..],
            &["marketClose", "legal"][..],
            &["legalClose", "action"][..],
        ] {
            for pair in row.windows(2) {
                assert!(
                    (y(pair[0]) - y(pair[1])).abs() < 0.1,
                    "{pair:?} are on different rows"
                );
                assert!(x(pair[0]) < x(pair[1]), "{pair:?} are out of order");
            }
        }
        for pair in [
            "entry",
            "active",
            "renew",
            "investigate",
            "market",
            "legal",
            "action",
        ]
        .windows(2)
        {
            assert!(y(pair[0]) < y(pair[1]), "{pair:?} are out of order");
        }
        for (from, to) in [
            ("entry", "active"),
            ("renew", "investigate"),
            ("complaint", "investigate"),
            ("market", "legal"),
        ] {
            let edge = output
                .edges
                .iter()
                .find(|edge| edge.from == from && edge.to == to)
                .unwrap();
            assert!(
                edge.points.windows(2).any(|segment| {
                    let [(x1, y1), (x2, y2)] = [segment[0], segment[1]];
                    (x1 - x2).abs() > 10.0 && (y1 - y2).abs() > 10.0
                }),
                "{from} -> {to} has no diagonal segment"
            );
        }
        let right = output
            .nodes
            .values()
            .map(|node| node.x + node.width)
            .fold(0.0, f32::max);
        let feedback = output
            .edges
            .iter()
            .filter(|edge| edge.to == "entry")
            .collect::<Vec<_>>();
        assert_eq!(feedback.len(), 2);
        let lane = |edge: &EdgeLayout| {
            edge.points
                .windows(2)
                .find_map(|segment| {
                    let [(x1, y1), (x2, y2)] = [segment[0], segment[1]];
                    (x1 > right && (x1 - x2).abs() < 0.1 && (y1 - y2).abs() > 250.0).then_some(x1)
                })
                .unwrap_or_else(|| {
                    panic!("{} has no clearance to the right of the flow", edge.from)
                })
        };
        assert!((lane(feedback[0]) - lane(feedback[1])).abs() > 6.0);
        let ports = [
            feedback[0].points.last().unwrap(),
            feedback[1].points.last().unwrap(),
        ];
        assert!((ports[0].1 - ports[1].1).abs() > 8.0);
        let market = &output.nodes["market"];
        assert_eq!(market.label.lines, ["市场中心判断", "并建议处置方式"]);
        assert!(
            market.height < 200.0,
            "decision is {:.0} px tall",
            market.height
        );
        let entry = &output.nodes["entry"];
        for edge in feedback {
            let [start, outward, upward, end] = edge.points[..] else {
                panic!("{} needs two bends to reach the entry", edge.from);
            };
            assert!((outward.0 - upward.0).abs() < 0.1 && outward.1 > upward.1);
            assert!((end.0 - (entry.x + entry.width)).abs() < 0.1);
            assert!(end.1 > entry.y && end.1 < entry.y + entry.height);
            let anchor = edge.label_anchor.unwrap();
            assert!(anchor.0 > start.0 && anchor.0 < outward.0);
            assert!(anchor.1 >= start.1 && anchor.1 <= outward.1);
        }
        for edge in &output.edges {
            for node in output
                .nodes
                .values()
                .filter(|node| node.id != edge.from && node.id != edge.to)
            {
                assert!(
                    edge.points
                        .windows(2)
                        .all(|segment| !crosses_node(segment, node)),
                    "{} -> {} crosses {}",
                    edge.from,
                    edge.to,
                    node.id
                );
            }
        }
    }

    #[test]
    fn decision_label_break_respects_punctuation_and_manual_wrapping() {
        let label = "市场中心判断决定，安排处置方式";
        let offset = balanced_label_break(label).unwrap();
        assert!(!label[offset..].starts_with('，'));
        assert_eq!(
            balanced_label_break("市场中心判断<br/>并建议处置方式"),
            None
        );
        assert_eq!(balanced_label_break("法务部审核"), None);
    }

    #[test]
    fn project_gates_keep_the_forward_process_in_reading_order() {
        let source = include_str!("../../../fixtures/diagrams/project-gates.mmd");
        for (direction, horizontal, sign) in [
            ("TD", false, 1.0),
            ("BT", false, -1.0),
            ("LR", true, 1.0),
            ("RL", true, -1.0),
        ] {
            let parsed = crate::mermaid_parse::parse(&source.replacen("TD", direction, 1)).unwrap();
            let (output, backend) = layout(
                &parsed.graph,
                &Theme::modern(),
                &LayoutConfig::default(),
                None,
            );
            assert_eq!(backend, Backend::Elk);
            assert_eq!(output.nodes.len(), 14);
            assert_eq!(output.edges.len(), 18);
            for pair in ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "N"].windows(2) {
                let (a, b) = (&output.nodes[pair[0]], &output.nodes[pair[1]]);
                let (start, end) = if horizontal {
                    (a.x + a.width / 2.0, b.x + b.width / 2.0)
                } else {
                    (a.y + a.height / 2.0, b.y + b.height / 2.0)
                };
                assert!(
                    (end - start) * sign > 0.0,
                    "{direction}: {} must precede {} (positions {start}, {end})",
                    pair[0],
                    pair[1]
                );
            }
            for (edge, original) in output.edges.iter().zip(&parsed.graph.edges) {
                assert_eq!((&edge.from, &edge.to), (&original.from, &original.to));
                assert_eq!(edge.arrow_end, original.arrow_end);
                assert!(edge.points.len() >= 2);
                if original.label.is_some() {
                    assert!(edge.label.is_some() && edge.label_anchor.is_some());
                }
                if matches!(
                    (edge.from.as_str(), edge.to.as_str()),
                    ("J", "F" | "B") | ("N", "K" | "B")
                ) {
                    for segment in edge.points.windows(2) {
                        for node in output.nodes.values() {
                            if node.id == edge.from || node.id == edge.to {
                                continue;
                            }
                            assert!(
                                !crosses_node(segment, node),
                                "{direction}: feedback {} -> {} crosses {}",
                                edge.from,
                                edge.to,
                                node.id
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cycles_without_a_source_and_self_loops_remain_complete() {
        let parsed = crate::mermaid_parse::parse(
            "flowchart TD\nA --> B\nB --> C\nC --> A\nB -->|重试| B\nX --> Y\nY --> X",
        )
        .unwrap();
        let (output, backend) = layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        );
        assert_eq!(backend, Backend::Elk);
        assert_eq!(output.nodes.len(), 5);
        assert_eq!(output.edges.len(), 6);
        assert!(output.nodes["A"].y < output.nodes["B"].y);
        assert!(output.nodes["B"].y < output.nodes["C"].y);
        assert!(output.edges.iter().all(|edge| edge.points.len() >= 2));
        let retry = &output.edges[3];
        assert_eq!((&retry.from, &retry.to), (&"B".into(), &"B".into()));
        assert_eq!(retry.label.as_ref().unwrap().lines.join(""), "重试");
        assert!(retry.label_anchor.is_some());
    }

    #[test]
    fn declaration_order_does_not_reverse_an_acyclic_process() {
        let parsed = crate::mermaid_parse::parse(
            "flowchart TD\nC[完成]\nB[处理]\nA[开始]\nA --> B\nB --> C",
        )
        .unwrap();
        let output = elk_layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        )
        .unwrap();
        assert!(output.nodes["A"].y < output.nodes["B"].y);
        assert!(output.nodes["B"].y < output.nodes["C"].y);
    }

    #[test]
    fn isolated_subgraph_retains_its_explicit_direction() {
        let parsed = parse_mermaid_strict(
            "flowchart TD\nsubgraph G[阶段]\ndirection LR\nA --> B\nend\nX --> Y",
        )
        .unwrap();
        let output = elk_layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        )
        .unwrap();
        assert!(output.nodes["B"].x > output.nodes["A"].x + output.nodes["A"].width);
        assert!((output.nodes["B"].y - output.nodes["A"].y).abs() < 0.01);
        assert!(output.nodes["Y"].y > output.nodes["X"].y);
    }

    #[test]
    fn edge_terminals_match_the_svg_nodes_top_left_coordinates() {
        let parsed = parse_mermaid_strict("flowchart TD\nA[开始] --> B[完成]").unwrap();
        let output = elk_layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        )
        .unwrap();
        let (a, b) = (&output.nodes["A"], &output.nodes["B"]);
        let (start, end) = (
            output.edges[0].points[0],
            *output.edges[0].points.last().unwrap(),
        );
        assert!((start.0 - a.x - a.width / 2.0).abs() < 0.01);
        assert!((start.1 - a.y - a.height).abs() < 0.01);
        assert!((end.0 - b.x - b.width / 2.0).abs() < 0.01);
        assert!((end.1 - b.y).abs() < 0.01);
    }

    #[test]
    fn flowcharts_use_elk_and_retain_every_node_edge_and_label() {
        let parsed = parse_mermaid_strict(
            "flowchart LR\nA[开始] -->|下一步| B{保存？}\nB -->|是| C[完成]\nB -->|否| A",
        )
        .unwrap();
        let (layout, backend) = layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            parsed.init_config.as_ref(),
        );
        assert_eq!(
            backend,
            Backend::Elk,
            "flowcharts must actually use the ELK layout engine"
        );
        assert_eq!(layout.nodes.len(), parsed.graph.nodes.len());
        assert_eq!(layout.edges.len(), parsed.graph.edges.len());
        assert!(
            layout
                .nodes
                .values()
                .all(|node| node.x.is_finite() && node.y.is_finite())
        );
        assert!(layout.edges.iter().all(|edge| edge.points.len() >= 2));
        assert_eq!(
            layout.edges[0].label.as_ref().unwrap().lines.join(""),
            "下一步"
        );
        assert!(layout.width > 0.0 && layout.height > 0.0);
    }

    #[test]
    fn nested_groups_and_cross_group_edges_keep_absolute_coordinates() {
        let parsed = parse_mermaid_strict("flowchart TD\nsubgraph Outer[外部]\nsubgraph Inner[内部]\nA[开始] --> B[处理]\nend\nB --> C[继续]\nend\nC --> D[完成]").unwrap();
        let output = elk_layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        )
        .unwrap();
        assert_eq!(output.subgraphs.len(), 2);
        for group in &output.subgraphs {
            for id in &group.nodes {
                if let Some(node) = output.nodes.get(id) {
                    assert!(node.x >= group.x - 0.01, "{id} outside {}", group.label);
                    assert!(
                        node.y >= group.y + group.label_block.height + 12.0 - 0.01,
                        "{id} overlaps {} header",
                        group.label
                    );
                    assert!(node.x + node.width <= group.x + group.width + 0.01);
                    assert!(node.y + node.height <= group.y + group.height + 0.01);
                }
            }
        }
        assert_eq!(output.edges.len(), 3);
        assert!(output.edges.iter().all(|edge| edge.points.len() >= 2));
        assert!(output.nodes["D"].y > output.nodes["C"].y);
    }

    #[test]
    fn elk_retains_direction_styles_links_and_explicit_native_selection() {
        for (direction, axis, sign) in [
            ("LR", 0, 1.0),
            ("RL", 0, -1.0),
            ("TD", 1, 1.0),
            ("BT", 1, -1.0),
        ] {
            let parsed = parse_mermaid_strict(&format!("flowchart {direction}\nA[开始] --> B[完成]\nstyle A fill:#FF0000\nlinkStyle 0 stroke:#123456,stroke-width:3px\nclick A \"https://example.com\"")).unwrap();
            let output = elk_layout(
                &parsed.graph,
                &Theme::modern(),
                &LayoutConfig::default(),
                None,
            )
            .unwrap();
            let (a, b) = (&output.nodes["A"], &output.nodes["B"]);
            let delta = if axis == 0 { b.x - a.x } else { b.y - a.y };
            assert!(delta * sign > 0.0, "direction {direction}");
            assert_eq!(a.style.fill.as_deref(), Some("#FF0000"));
            assert_eq!(a.link.as_ref().unwrap().url, "https://example.com");
            assert_eq!(
                output.edges[0].override_style.stroke.as_deref(),
                Some("#123456")
            );
        }
        let parsed = parse_mermaid_strict(
            "%%{init: {\"flowchart\": {\"defaultRenderer\": \"dagre\"}}}%%\nflowchart LR\nA --> B",
        )
        .unwrap();
        assert_eq!(
            layout(
                &parsed.graph,
                &Theme::modern(),
                &LayoutConfig::default(),
                parsed.init_config.as_ref()
            )
            .1,
            Backend::Native
        );
        let parsed = parse_mermaid_strict("sequenceDiagram\nAlice->>Bob: Hello").unwrap();
        assert_eq!(
            layout(
                &parsed.graph,
                &Theme::modern(),
                &LayoutConfig::default(),
                None
            )
            .1,
            Backend::Native
        );
    }

    #[test]
    fn arrows_touch_diamond_and_circle_outlines_with_multiple_ports() {
        let parsed = parse_mermaid_strict(
            "flowchart LR\nA --> D{判断}\nB --> D\nC --> D\nD --> E((结束))\nA --> E\nB --> E",
        )
        .unwrap();
        let output = elk_layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        )
        .unwrap();
        for edge in &output.edges {
            let node = &output.nodes[&edge.to];
            let point = edge.points.last().unwrap();
            let dx = (point.0 - node.x - node.width / 2.0) / (node.width / 2.0);
            let dy = (point.1 - node.y - node.height / 2.0) / (node.height / 2.0);
            let distance = if node.shape == NodeShape::Diamond {
                dx.abs() + dy.abs()
            } else {
                (dx * dx + dy * dy).sqrt()
            };
            assert!(
                (distance - 1.0).abs() < 0.02,
                "{} arrow misses outline: {distance}",
                node.id
            );
        }
    }

    #[test]
    fn group_endpoints_and_wide_headers_do_not_resize_leaf_shapes() {
        let parsed = parse_mermaid_strict("flowchart LR\nsubgraph G[包含多个节点的阶段标题]\nA((开始)) --> B{确认}\nend\nG --> C[结束]").unwrap();
        let output = elk_layout(
            &parsed.graph,
            &Theme::modern(),
            &LayoutConfig::default(),
            None,
        )
        .unwrap();
        assert_eq!(output.nodes["A"].width, output.nodes["A"].height);
        assert!(output.nodes["G"].hidden);
        assert_eq!(output.edges[1].from, "G");
        let group = &output.subgraphs[0];
        let start = output.edges[1].points[0];
        let boundary = ((start.0 - group.x - group.width / 2.0) / (group.width / 2.0))
            .abs()
            .max(((start.1 - group.y - group.height / 2.0) / (group.height / 2.0)).abs());
        assert!((boundary - 1.0).abs() < 0.01);
    }
}
