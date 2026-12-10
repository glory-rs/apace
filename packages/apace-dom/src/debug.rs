use apace_traits::node_id::NodeId;
use parley::layout::PositionedLayoutItem;

use crate::BaseDocument;
use crate::layout::TakiaDebugTree;

impl BaseDocument {
    pub fn print_takia_tree(&self) {
        let root_id = crate::takia_node_id(self.root_element().id);
        takia::print_tree(&TakiaDebugTree(self), root_id);
        for &node_id in &self.sub_document_nodes {
            if let Some(sub_doc) = self.nodes[node_id].subdoc() {
                println!("\n=== Subdocument (node {node_id:?}) ===");
                sub_doc.inner().print_takia_tree();
            }
        }
    }

    pub fn debug_log_node(&self, node_id: NodeId) {
        let node = &self.nodes[node_id];

        #[cfg(feature = "tracing")]
        {
            tracing::info!("Layout: {:?}", node.final_layout());
            tracing::info!("Display: {:?}", node.takia_display());
        }

        println!("\nNode {} {}", node.id, node.node_debug_str());

        println!("Attrs:");

        for attr in node.attrs().into_iter().flatten() {
            println!("    {}: {}", attr.name.local, attr.value);
        }

        if node.flags.is_inline_root() {
            let inline_layout = &node
                .data
                .downcast_element()
                .unwrap()
                .inline_layout_data
                .as_ref()
                .unwrap();

            println!(
                "Size: {}x{}",
                inline_layout.layout.width(),
                inline_layout.layout.height()
            );
            println!("Text content: {:?}", inline_layout.text);
            println!("Inline Boxes:");
            for ibox in inline_layout.layout.inline_boxes() {
                print!("(id: {}) ", ibox.id);
            }
            println!();
            println!("Lines:");
            for (i, line) in inline_layout.layout.lines().enumerate() {
                let metrics = line.metrics();
                let x = metrics.inline_min_coord;
                let y = metrics.block_min_coord;
                let w = metrics.inline_max_coord - metrics.inline_min_coord;
                let h = metrics.block_max_coord - metrics.block_min_coord;
                println!("Line {i}: x:{x} y:{y} width:{w} height:{h}");
                for item in line.items() {
                    print!("  ");
                    match item {
                        PositionedLayoutItem::GlyphRun(run) => {
                            print!(
                                "RUN (x: {}, w: {}) ",
                                run.offset().round(),
                                run.run().advance()
                            )
                        }
                        PositionedLayoutItem::InlineBox(ibox) => print!(
                            "BOX {:?} (id: {} x: {} y: {} w: {}, h: {})",
                            ibox.kind,
                            ibox.id,
                            ibox.x.round(),
                            ibox.y.round(),
                            ibox.width.round(),
                            ibox.height.round()
                        ),
                    }
                    println!();
                }
            }
        }

        let layout = node.final_layout();
        println!("Layout:");
        println!(
            "  x: {x} y: {y} w: {width} h: {height} overflow: l:{ol} r:{or} t:{overflow_top} b:{ob}",
            x = layout.location.x,
            y = layout.location.y,
            width = layout.size.width,
            height = layout.size.height,
            ol = layout.scrollable_overflow_rect.left(),
            or = layout.scrollable_overflow_rect.right(),
            overflow_top = layout.scrollable_overflow_rect.top(),
            ob = layout.scrollable_overflow_rect.bottom(),
        );
        println!(
            "  border: l:{l} r:{r} t:{t} b:{b}",
            l = layout.border.left,
            r = layout.border.right,
            t = layout.border.top,
            b = layout.border.bottom,
        );
        println!(
            "  padding: l:{l} r:{r} t:{t} b:{b}",
            l = layout.padding.left,
            r = layout.padding.right,
            t = layout.padding.top,
            b = layout.padding.bottom,
        );
        println!(
            "  margin: l:{l} r:{r} t:{t} b:{b}",
            l = layout.margin.left,
            r = layout.margin.right,
            t = layout.margin.top,
            b = layout.margin.bottom,
        );
        println!("Parent: {:?}", node.parent);

        let children: Vec<_> = node
            .children
            .iter()
            .map(|id| &self.nodes[*id])
            .map(|node| (node.id, node.order(), node.node_debug_str()))
            .collect();
        println!("Children: {children:?}");

        println!("Layout Parent: {:?}", node.layout_parent.get());

        let layout_children: Option<Vec<_>> = node.layout_children.borrow().as_ref().map(|lc| {
            lc.iter()
                .map(|id| &self.nodes[*id])
                .map(|node| (node.id, node.order(), node.node_debug_str()))
                .collect()
        });
        if let Some(layout_children) = layout_children {
            println!("Layout Children: {layout_children:?}");
        }

        let paint_children: Option<Vec<_>> = node.paint_children.borrow().as_ref().map(|lc| {
            lc.iter()
                .map(|id| &self.nodes[*id])
                .map(|node| (node.id, node.order(), node.node_debug_str()))
                .collect()
        });
        if let Some(paint_children) = paint_children {
            println!("Paint Children: {paint_children:?}");
        }
        // takia::print_tree(&self.dom, node_id.into());
    }
}

#[cfg(test)]
mod tests {
    use apace_traits::shell::{ColorScheme, Viewport};
    use takia::{PrintTree, TraversePartialTree};

    use super::*;
    use crate::{DocumentConfig, qual_name, takia_node_id};

    #[test]
    fn prints_tree_from_shared_document_reference() {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(qual_name!("body", html), vec![]);
        let child = mutator.create_element(qual_name!("div", html), vec![]);
        mutator.set_style_property(child, "height", "20px");
        mutator.append_children(body, &[child]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root, &[html]);
        drop(mutator);
        doc.resolve(0.0);

        let doc: &BaseDocument = &doc;
        doc.print_takia_tree();

        let tree = TakiaDebugTree(doc);
        let body_id = takia_node_id(body);
        let child_id = takia_node_id(child);
        assert_eq!(tree.child_count(body_id), 1);
        assert_eq!(tree.get_child_id(body_id, 0), child_id);
        assert_eq!(tree.child_ids(body_id).collect::<Vec<_>>(), [child_id]);
        assert_eq!(tree.child_count(child_id), 0);
        assert_eq!(tree.child_ids(child_id).count(), 0);
        assert_eq!(tree.get_final_layout(child_id).size.height, 20.0);
        assert_eq!(
            tree.get_final_layout(child_id),
            *doc.nodes[child].final_layout()
        );

        let mut output = Vec::new();
        takia::write_tree(&mut output, &tree, takia_node_id(html)).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.lines().count(), 4);
        assert!(output.contains("BLOCK"));
    }
}
