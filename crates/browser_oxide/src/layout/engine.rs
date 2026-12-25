use crate::css_cascade::ComputedStyle;
use crate::css_values::property::{CssValue, PropertyId};
use crate::css_values::types::display::Display;
use crate::dom::node::{NodeData, NodeId};
use crate::dom::Dom;
use crate::layout::query::DOMRect;
use crate::layout::resolve::ResolveContext;
use crate::layout::style_map::computed_to_taffy;
use crate::layout::viewport::Viewport;
use std::collections::{HashMap, HashSet};
use taffy::prelude::*;

/// Step limit for the iterative DOM walk in `build_node`. A correct DOM has
/// at most `nodes.len()` unique ids; if the walker takes more steps than this
/// it is iterating a cycle and we panic with a clear message rather than
/// running until OS abort. 100K is several orders of magnitude beyond any
/// real document.
const LAYOUT_BUILD_LIMIT: usize = 100_000;

/// The layout engine. Converts a DOM + styles into positioned elements.
pub struct LayoutEngine {
    tree: TaffyTree,
    dom_to_taffy: HashMap<u32, taffy::NodeId>,
    viewport: Viewport,
    dirty: bool,
    root_taffy: Option<taffy::NodeId>,
}

impl LayoutEngine {
    pub fn new(viewport: Viewport) -> Self {
        Self {
            tree: TaffyTree::new(),
            dom_to_taffy: HashMap::new(),
            viewport,
            dirty: true,
            root_taffy: None,
        }
    }

    /// Mark layout as dirty (needs recomputation).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Compute layout for the entire DOM tree.
    pub fn compute(&mut self, dom: &Dom) {
        // Clear previous tree
        self.tree = TaffyTree::new();
        self.dom_to_taffy.clear();

        let ctx = ResolveContext {
            font_size: 16.0,
            root_font_size: 16.0,
            viewport_w: self.viewport.width,
            viewport_h: self.viewport.height,
        };

        // Build taffy tree from DOM
        let root = self.build_node(dom, NodeId::DOCUMENT, &ctx);
        self.root_taffy = root;

        // Run layout
        if let Some(root_id) = self.root_taffy {
            let avail = taffy::Size {
                width: AvailableSpace::Definite(self.viewport.width),
                height: AvailableSpace::Definite(self.viewport.height),
            };
            self.tree.compute_layout(root_id, avail).ok();
        }

        self.dirty = false;
    }

    /// Ensure layout is computed (lazy).
    pub fn ensure_computed(&mut self, dom: &Dom) {
        if self.dirty {
            self.compute(dom);
        }
    }

    /// Get the bounding rect of a node.
    pub fn get_bounding_rect(&mut self, dom: &Dom, node_id: NodeId) -> DOMRect {
        self.ensure_computed(dom);

        // Accumulate absolute position by walking up the taffy tree
        let taffy_id = match self.dom_to_taffy.get(&node_id.to_raw()) {
            Some(id) => *id,
            None => return DOMRect::default(),
        };

        let layout = match self.tree.layout(taffy_id) {
            Ok(l) => *l,
            Err(_) => return DOMRect::default(),
        };

        // Get absolute position by summing ancestor positions
        let (abs_x, abs_y) = self.absolute_position(taffy_id);

        // DOMRect::new quantizes to 1/64 px via LayoutUnit (Blink-coherent).
        DOMRect::new(
            abs_x as f64,
            abs_y as f64,
            layout.size.width as f64,
            layout.size.height as f64,
        )
    }

    /// Get offsetWidth (width including padding + border).
    pub fn get_offset_width(&mut self, dom: &Dom, node_id: NodeId) -> f64 {
        self.ensure_computed(dom);
        self.taffy_size(node_id).0
    }

    /// Get offsetHeight.
    pub fn get_offset_height(&mut self, dom: &Dom, node_id: NodeId) -> f64 {
        self.ensure_computed(dom);
        self.taffy_size(node_id).1
    }

    /// Get offsetTop (position relative to offsetParent).
    pub fn get_offset_top(&mut self, dom: &Dom, node_id: NodeId) -> f64 {
        self.ensure_computed(dom);
        self.taffy_position(node_id).1
    }

    /// Get offsetLeft.
    pub fn get_offset_left(&mut self, dom: &Dom, node_id: NodeId) -> f64 {
        self.ensure_computed(dom);
        self.taffy_position(node_id).0
    }

    /// Content-box `(width, height)` of a node — its border box minus
    /// borders and padding. For an `<iframe>` this is the nested browsing
    /// context's viewport size. `None` if the node generates no box.
    pub fn content_box_size(&mut self, dom: &Dom, node_id: NodeId) -> Option<(f64, f64)> {
        self.ensure_computed(dom);
        let id = self.dom_to_taffy.get(&node_id.to_raw())?;
        let l = self.tree.layout(*id).ok()?;
        let w = l.size.width - l.border.left - l.border.right - l.padding.left - l.padding.right;
        let h = l.size.height - l.border.top - l.border.bottom - l.padding.top - l.padding.bottom;
        Some((f64::from(w.max(0.0)), f64::from(h.max(0.0))))
    }

    // --- Internal ---

    /// Build a taffy subtree rooted at `root`. Iterative post-order DFS:
    /// each node is "visited" first to enqueue its children, then "finished"
    /// after all descendants are processed so children's taffy IDs are
    /// available via `self.dom_to_taffy` when we call `tree.new_with_children`.
    /// `visited` + step counter guard against arena cycles (impossible given
    /// the cycle assertions in `Dom::append_child`/`insert_before`, but
    /// provides a clear panic if state ever becomes corrupt).
    fn build_node(
        &mut self,
        dom: &Dom,
        root: NodeId,
        ctx: &ResolveContext,
    ) -> Option<taffy::NodeId> {
        enum Work {
            Visit(NodeId),
            Finish(NodeId),
        }
        let mut stack: Vec<Work> = vec![Work::Visit(root)];
        let mut visited: HashSet<NodeId> = HashSet::with_capacity(64);
        let mut steps: usize = 0;
        while let Some(work) = stack.pop() {
            match work {
                Work::Visit(node_id) => {
                    if !visited.insert(node_id) {
                        continue;
                    }
                    steps += 1;
                    if steps > LAYOUT_BUILD_LIMIT {
                        panic!(
                            "Layout build cycle from {:?} — visited {} unique nodes",
                            root,
                            visited.len()
                        );
                    }
                    // Schedule Finish first so it pops after all children.
                    stack.push(Work::Finish(node_id));
                    // Push children in reverse for document order on pop.
                    let kids = rendered_children(dom, node_id);
                    for c in kids.into_iter().rev() {
                        stack.push(Work::Visit(c));
                    }
                }
                Work::Finish(node_id) => {
                    self.finish_node(dom, node_id, ctx);
                }
            }
        }
        self.dom_to_taffy.get(&root.to_raw()).copied()
    }

    /// Build the taffy node for `node_id` using already-built children
    /// recorded in `self.dom_to_taffy` (set by prior Finish calls in
    /// post-order). Returns nothing — the result lives in `dom_to_taffy`.
    fn finish_node(&mut self, dom: &Dom, node_id: NodeId, ctx: &ResolveContext) {
        let node = match dom.get(node_id) {
            Some(n) => n,
            None => return,
        };

        // Collect already-built children's taffy IDs in document order.
        // Children that returned None (e.g. display:none, unsupported node
        // type) are absent from dom_to_taffy and naturally filtered out.
        let children: Vec<taffy::NodeId> = rendered_children(dom, node_id)
            .into_iter()
            .filter_map(|cid| self.dom_to_taffy.get(&cid.to_raw()).copied())
            .collect();

        let taffy_id = match &node.data {
            NodeData::Document | NodeData::DocumentFragment => {
                let style = taffy::Style {
                    display: taffy::Display::Block,
                    size: taffy::Size {
                        width: Dimension::length(ctx.viewport_w),
                        height: Dimension::auto(),
                    },
                    ..Default::default()
                };
                match self.tree.new_with_children(style, &children) {
                    Ok(id) => id,
                    Err(_) => return,
                }
            }
            NodeData::Element(elem) => {
                // UA-stylesheet defaults first, then the style attribute on top.
                let mut cascaded = Self::parse_declarations(&ua_declarations(elem));
                if let Some(attr) = elem.attrs.iter().find(|a| a.name.local == "style") {
                    cascaded.extend(Self::parse_declarations(&attr.value));
                }
                let computed = ComputedStyle::resolve(&cascaded, None);
                if let Some(CssValue::Display(Display::None)) = computed.get(&PropertyId::Display) {
                    return;
                }
                let taffy_style = computed_to_taffy(&computed, ctx);
                match self.tree.new_with_children(taffy_style, &children) {
                    Ok(id) => id,
                    Err(_) => return,
                }
            }
            NodeData::Text(text) => {
                let char_count = text.chars().count() as f32;
                let width = char_count * ctx.font_size * 0.6;
                let height = ctx.font_size * 1.2;
                let style = taffy::Style {
                    size: taffy::Size {
                        width: Dimension::length(width),
                        height: Dimension::length(height),
                    },
                    ..Default::default()
                };
                match self.tree.new_leaf(style) {
                    Ok(id) => id,
                    Err(_) => return,
                }
            }
            _ => return,
        };
        self.dom_to_taffy.insert(node_id.to_raw(), taffy_id);
    }

    fn parse_declarations(css: &str) -> HashMap<PropertyId, CssValue> {
        let mut map = HashMap::new();
        let (decls, _) = crate::css_parser::parse_declaration_list(css);
        for decl in &decls {
            if let Ok(props) =
                crate::css_values::parse_property(decl.name, &decl.value, decl.important)
            {
                for prop in props {
                    map.insert(prop.property, prop.value);
                }
            }
        }
        map
    }

    fn absolute_position(&self, taffy_id: taffy::NodeId) -> (f32, f32) {
        let mut x = 0.0f32;
        let mut y = 0.0f32;
        let mut current = taffy_id;
        loop {
            if let Ok(layout) = self.tree.layout(current) {
                x += layout.location.x;
                y += layout.location.y;
            }
            match self.tree.parent(current) {
                Some(parent) => current = parent,
                None => break,
            }
        }
        (x, y)
    }

    fn taffy_size(&self, node_id: NodeId) -> (f64, f64) {
        match self.dom_to_taffy.get(&node_id.to_raw()) {
            Some(taffy_id) => match self.tree.layout(*taffy_id) {
                Ok(layout) => (
                    crate::layout::layout_unit::LayoutUnit::from_taffy_f32(layout.size.width)
                        .to_f64_px(),
                    crate::layout::layout_unit::LayoutUnit::from_taffy_f32(layout.size.height)
                        .to_f64_px(),
                ),
                Err(_) => (0.0, 0.0),
            },
            None => (0.0, 0.0),
        }
    }

    fn taffy_position(&self, node_id: NodeId) -> (f64, f64) {
        match self.dom_to_taffy.get(&node_id.to_raw()) {
            Some(taffy_id) => match self.tree.layout(*taffy_id) {
                Ok(layout) => (
                    crate::layout::layout_unit::LayoutUnit::from_taffy_f32(layout.location.x)
                        .to_f64_px(),
                    crate::layout::layout_unit::LayoutUnit::from_taffy_f32(layout.location.y)
                        .to_f64_px(),
                ),
                Err(_) => (0.0, 0.0),
            },
            None => (0.0, 0.0),
        }
    }
}

/// Children that generate boxes under `node` in the flat (composed) tree:
/// a shadow host renders its shadow tree in place of its light children
/// (slot assignment is not modelled).
fn rendered_children(dom: &Dom, node: NodeId) -> Vec<NodeId> {
    match dom.get(node).and_then(|n| n.as_element()).and_then(|e| e.shadow_root) {
        Some(shadow) => dom.children(shadow),
        None => dom.children(node),
    }
}

/// The subset of the HTML UA stylesheet (HTML §15 "Rendering") and
/// presentational hints that affect box geometry, as declaration text for
/// `elem`. Replaced elements get their default object size (300×150) and
/// `width`/`height` attribute hints.
fn ua_declarations(elem: &crate::dom::node::ElementData) -> String {
    let tag = elem.name.local.to_ascii_lowercase();
    let attr = |name: &str| {
        elem.attrs
            .iter()
            .find(|a| a.name.local.eq_ignore_ascii_case(name))
            .map(|a| a.value.trim())
    };
    if attr("hidden").is_some() {
        return "display: none".to_string();
    }
    let mut css = String::new();
    match tag.as_str() {
        "head" | "script" | "style" | "title" | "meta" | "link" | "template" | "noscript"
        | "base" => return "display: none".to_string(),
        "body" => css.push_str("margin: 8px;"),
        "iframe" => css.push_str("border: 2px inset; width: 300px; height: 150px;"),
        "canvas" | "video" | "embed" | "object" => css.push_str("width: 300px; height: 150px;"),
        _ => {}
    }
    if matches!(tag.as_str(), "iframe" | "canvas" | "video" | "embed" | "object" | "img") {
        for dim in ["width", "height"] {
            if let Some(v) = attr(dim).and_then(dimension_hint) {
                css.push_str(&format!("{dim}: {v};"));
            }
        }
    }
    css
}

/// HTML "maps to the dimension property": a non-negative number (px) or
/// percentage, parsed leniently from the leading digits as browsers do.
fn dimension_hint(value: &str) -> Option<String> {
    let end = value
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(value.len());
    let n: f64 = value[..end].parse().ok()?;
    Some(if value[end..].starts_with('%') {
        format!("{n}%")
    } else {
        format!("{n}px")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::node::{Attribute, QualName};

    fn make_dom_with_child(tag: &str, attrs: &[(&str, &str)]) -> Dom {
        let mut dom = Dom::new();
        let html = dom.create_element(QualName::new("html"), vec![]);
        dom.append_child(NodeId::DOCUMENT, html);
        let body = dom.create_element(QualName::new("body"), vec![]);
        dom.append_child(html, body);
        let attrs = attrs
            .iter()
            .map(|&(k, v)| Attribute {
                name: QualName::new(k),
                value: v.to_string(),
            })
            .collect();
        let child = dom.create_element(QualName::new(tag), attrs);
        dom.append_child(body, child);
        dom
    }

    fn make_dom_with_styled_div(style: &str) -> Dom {
        make_dom_with_child("div", &[("style", style)])
    }

    /// Border-box `(x, y, width, height)` of the single body child.
    fn child_rect(dom: &Dom) -> (f64, f64, f64, f64) {
        let mut engine = LayoutEngine::new(Viewport::new(1000.0, 800.0));
        let html = dom.child_elements(NodeId::DOCUMENT)[0];
        let body = dom.child_elements(html)[0];
        let el = dom.child_elements(body)[0];
        let r = engine.get_bounding_rect(dom, el);
        (r.x, r.y, r.width, r.height)
    }

    #[test]
    fn layout_basic_div() {
        // Content-box size exactly; no phantom `medium` border (initial
        // border-style is none), inside body's 8px UA margin.
        let dom = make_dom_with_styled_div("width: 200px; height: 100px");
        assert_eq!(child_rect(&dom), (8.0, 8.0, 200.0, 100.0));
    }

    #[test]
    fn border_width_applies_only_with_visible_style() {
        let w = |style: &str| child_rect(&make_dom_with_styled_div(style)).2;
        assert_eq!(w("width: 100px; border: 2px solid red"), 104.0);
        assert_eq!(w("width: 100px; border-width: 5px"), 100.0, "style none ⇒ no border");
        assert_eq!(w("width: 100px; border: 4px solid; border-style: none"), 100.0);
        assert_eq!(w("width: 100px; border-left: 3px dashed"), 103.0);
        assert_eq!(w("width: 100px; border: solid"), 106.0, "omitted width ⇒ medium");
    }

    #[test]
    fn replaced_elements_get_ua_size_border_and_attribute_hints() {
        // iframe: 300×150 default object size + 2px inset UA border.
        let (_, _, w, h) = child_rect(&make_dom_with_child("iframe", &[]));
        assert_eq!((w, h), (304.0, 154.0));
        let (_, _, w, h) = child_rect(&make_dom_with_child(
            "iframe",
            &[("style", "border: none; width: 0; height: 0; position: absolute")],
        ));
        assert_eq!((w, h), (0.0, 0.0));
        let (_, _, w, h) =
            child_rect(&make_dom_with_child("canvas", &[("width", "120"), ("height", "40")]));
        assert_eq!((w, h), (120.0, 40.0));
        // The style attribute beats presentational hints.
        let (_, _, w, _) = child_rect(&make_dom_with_child(
            "img",
            &[("width", "50"), ("style", "width: 70px")],
        ));
        assert_eq!(w, 70.0);
    }

    #[test]
    fn non_rendered_elements_have_no_box() {
        for (tag, attrs) in [("script", vec![]), ("div", vec![("hidden", "")])] {
            let dom = make_dom_with_child(tag, &attrs);
            assert_eq!(child_rect(&dom), (0.0, 0.0, 0.0, 0.0), "{tag} {attrs:?}");
        }
    }

    #[test]
    fn layout_text_node_has_size() {
        let mut dom = Dom::new();
        let html = dom.create_element(QualName::new("html"), vec![]);
        dom.append_child(NodeId::DOCUMENT, html);
        let body = dom.create_element(QualName::new("body"), vec![]);
        dom.append_child(html, body);
        let text = dom.create_text("Hello world".to_string());
        dom.append_child(body, text);

        let viewport = Viewport::new(1920.0, 1080.0);
        let mut engine = LayoutEngine::new(viewport);
        engine.compute(&dom);

        let (w, h) = engine.taffy_size(text);
        assert!(w > 0.0, "text width should be > 0, got {}", w);
        assert!(h > 0.0, "text height should be > 0, got {}", h);
    }

    #[test]
    fn layout_offset_width() {
        let dom = make_dom_with_styled_div("width: 300px; height: 150px");
        let viewport = Viewport::new(1920.0, 1080.0);
        let mut engine = LayoutEngine::new(viewport);

        let html = dom.child_elements(NodeId::DOCUMENT)[0];
        let body = dom.child_elements(html)[0];
        let div = dom.child_elements(body)[0];

        let w = engine.get_offset_width(&dom, div);
        assert!(w >= 300.0, "offsetWidth should be >= 300, got {}", w);
        let h = engine.get_offset_height(&dom, div);
        assert!(h >= 150.0, "offsetHeight should be >= 150, got {}", h);
    }

    #[test]
    fn dirty_tracking() {
        let dom = make_dom_with_styled_div("width: 100px");
        let viewport = Viewport::new(1920.0, 1080.0);
        let mut engine = LayoutEngine::new(viewport);

        assert!(engine.dirty);
        engine.compute(&dom);
        assert!(!engine.dirty);
        engine.mark_dirty();
        assert!(engine.dirty);
    }

    #[test]
    fn dom_rect_from_layout() {
        let layout = taffy::Layout::new();
        let rect = DOMRect::from_taffy_layout(&layout);
        assert_eq!(rect.width, 0.0);
    }
}
