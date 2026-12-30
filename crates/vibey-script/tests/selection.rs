use apace_dom::{Document, DocumentConfig};
use apace_vibey_script::ScriptDocument;

fn select(html: &str, script: &str) -> Vec<String> {
    let mut doc = ScriptDocument::from_html(html, DocumentConfig::default());
    doc.eval(script);
    assert_eq!(doc.take_js_errors(), Vec::<String>::new());
    doc.take_messages()
}

#[test]
fn selection_identity_and_empty_state() {
    assert_eq!(
        select(
            "<div>x</div>",
            r#"
        const s = window.getSelection();
        __apace_send_message(String(s === getSelection() && s === document.getSelection()));
        __apace_send_message(String(s));
        s.removeAllRanges();
        __apace_send_message(s.toString());
    "#
        ),
        ["true", "", ""]
    );
}

#[test]
fn selects_math_auto_transformed_character() {
    assert_eq!(
        select(
            "<span id='test' style='text-transform:math-auto'>h</span>",
            r#"
        const text = test.firstChild;
        getSelection().setBaseAndExtent(text, 0, text, 1);
        __apace_send_message(String(getSelection()));
        __apace_send_message(text.data);
    "#
        ),
        ["ℎ", "h"]
    );
}

#[test]
fn selection_uses_utf16_offsets_in_both_directions() {
    assert_eq!(
        select(
            "<div id='test'>a😀éb</div>",
            r#"
        const text = test.firstChild, s = getSelection();
        s.setBaseAndExtent(text, 1, text, 4);
        __apace_send_message(String(s));
        s.setBaseAndExtent(text, 4, text, 1);
        __apace_send_message(String(s));
        s.setBaseAndExtent(text, 2, text, 2);
        __apace_send_message(String(s));
    "#
        ),
        ["😀é", "😀é", ""]
    );
}

#[test]
fn maps_multiple_text_nodes_and_element_child_offsets() {
    assert_eq!(
        select(
            "<div id='test'>hello <b id='bold'>world</b>!</div>",
            r#"
        const s = getSelection();
        s.setBaseAndExtent(test.firstChild, 3, bold.firstChild, 3);
        __apace_send_message(String(s));
        s.setBaseAndExtent(test, 1, test, 2);
        __apace_send_message(String(s));
        s.setBaseAndExtent(test, 0, test, 3);
        __apace_send_message(String(s));
    "#
        ),
        ["lo wor", "world", "hello world!"]
    );
}

#[test]
fn maps_collapsed_whitespace_and_case_expansions() {
    assert_eq!(
        select(
            "<div id='test' style='text-transform:uppercase'>  a  ß  b </div>",
            r#"
        const s = getSelection(), text = test.firstChild;
        s.setBaseAndExtent(text, 5, text, 6);
        __apace_send_message(String(s));
        s.setBaseAndExtent(text, 0, text, text.data.length);
        __apace_send_message(String(s));
    "#
        ),
        ["SS", "A SS B"]
    );
}

#[test]
fn selection_is_recomputed_after_style_changes() {
    assert_eq!(
        select(
            "<div id='test'>h</div>",
            r#"
        const s = getSelection(), text = test.firstChild;
        s.setBaseAndExtent(text, 0, text, 1);
        __apace_send_message(String(s));
        test.style.textTransform = 'math-auto';
        __apace_send_message(String(s));
        test.remove();
        __apace_send_message(String(s));
    "#
        ),
        ["h", "ℎ", ""]
    );
}

#[test]
fn invalid_offsets_throw_without_changing_selection() {
    assert_eq!(
        select(
            "<div id='test'>abc</div>",
            r#"
        const s = getSelection(), text = test.firstChild;
        s.setBaseAndExtent(text, 0, text, 1);
        try { s.setBaseAndExtent(text, 0, text, 4); }
        catch (error) { __apace_send_message(error.name); }
        const detached = document.createTextNode('x');
        s.setBaseAndExtent(detached, 0, detached, 1);
        __apace_send_message(String(s));
        s.empty();
        __apace_send_message(String(s));
    "#
        ),
        ["IndexSizeError", "a", ""]
    );
}

#[test]
fn selects_across_inline_roots_and_anonymous_blocks() {
    assert_eq!(
        select(
            "<div id='test'>before<p id='middle'>middle</p>after</div>",
            r#"
        const s = getSelection();
        s.setBaseAndExtent(test.firstChild, 2, test.lastChild, 3);
        __apace_send_message(String(s));
        s.setBaseAndExtent(test.lastChild, 3, test.firstChild, 2);
        __apace_send_message(String(s));
    "#
        ),
        ["fore middle aft", "fore middle aft"]
    );
}

#[test]
fn hidden_content_and_comments_do_not_shift_offsets() {
    assert_eq!(
        select(
            "<div id='test'>a<span style='display:none'>invisible</span><!--comment-->bc</div>",
            r#"
        const s = getSelection();
        s.setBaseAndExtent(test.lastChild, 0, test.lastChild, 1);
        __apace_send_message(String(s));
        s.setBaseAndExtent(test.childNodes[2], 3, test.lastChild, 1);
        __apace_send_message(String(s));
    "#
        ),
        ["b", "b"]
    );
}

#[test]
fn preserves_whitespace_and_forced_line_breaks() {
    assert_eq!(
        select(
            "<div id='test' style='white-space:pre'>a  b<br>c</div>",
            r#"
        const s = getSelection();
        s.setBaseAndExtent(test, 0, test, 3);
        __apace_send_message(String(s));
    "#
        ),
        ["a  b\nc"]
    );
}

#[test]
fn element_boundaries_map_across_block_children() {
    assert_eq!(
        select(
            "<div id='test'><p>abc</p><p>def</p></div>",
            r#"
        const s = getSelection();
        s.setBaseAndExtent(test, 0, test, 2);
        __apace_send_message(String(s));
        s.setBaseAndExtent(test, 1, test, 2);
        __apace_send_message(String(s));
    "#
        ),
        ["abc def", "def"]
    );
}

#[test]
fn preserves_pre_line_segment_breaks() {
    assert_eq!(
        select(
            "<div id='test' style='white-space:pre-line'>a  \n  b</div>",
            r#"
        const s = getSelection(), text = test.firstChild;
        s.setBaseAndExtent(text, 0, text, text.data.length);
        __apace_send_message(String(s));
        s.setBaseAndExtent(text, 6, text, 7);
        __apace_send_message(String(s));
    "#
        ),
        ["a\nb", "b"]
    );
}

#[test]
fn native_selection_changes_replace_script_selection() {
    let mut doc = ScriptDocument::from_html("<div id='test'>abc</div>", DocumentConfig::default());
    doc.eval(
        "const s = getSelection(); s.setBaseAndExtent(test.firstChild, 1, test.firstChild, 3); const old = s.getRangeAt(0);",
    );
    {
        let mut inner = doc.inner_mut();
        let root = inner.query_selector("#test").unwrap().unwrap();
        inner.set_text_selection(root, 0, root, 1);
    }
    doc.eval("old.selectNodeContents(test); __apace_send_message(String(s));");
    doc.inner_mut().clear_text_selection();
    doc.eval("__apace_send_message(String(s));");
    assert_eq!(doc.take_js_errors(), Vec::<String>::new());
    assert_eq!(doc.take_messages(), ["a", ""]);
}

#[test]
fn removed_combining_marks_do_not_consume_the_next_character() {
    assert_eq!(
        select(
            "<span id='test' lang='el' style='text-transform:uppercase'>Ϊ́Ρ</span>",
            r#"
        const s = getSelection(), text = test.firstChild;
        s.setBaseAndExtent(text, 0, text, 3);
        __apace_send_message(String(s));
        s.setBaseAndExtent(text, 3, text, 4);
        __apace_send_message(String(s));
    "#
        ),
        ["Ϊ", "Ρ"]
    );
}

#[test]
fn retains_dom_endpoints_when_anonymous_inline_roots_are_rebuilt() {
    let mut doc =
        ScriptDocument::from_html("<div id='test'>h<p>x</p>y</div>", DocumentConfig::default());
    doc.eval("const s = getSelection(); s.setBaseAndExtent(test.firstChild, 0, test.firstChild, 1); test.style.textTransform = 'math-auto';");
    doc.inner_mut().resolve(0.0);
    doc.eval("__apace_send_message(String(s));");
    assert_eq!(doc.take_js_errors(), Vec::<String>::new());
    assert_eq!(doc.take_messages(), ["ℎ"]);
}

#[test]
fn live_range_uses_dom_offsets_and_selection_uses_rendered_offsets() {
    assert_eq!(
        select(
            "<div id='test' style='text-transform:uppercase'>ab  <b>cd</b>ef</div>",
            r#"
        const s = getSelection(), r = new Range();
        r.selectNodeContents(test);
        s.addRange(r);
        __apace_send_message(String(r));
        __apace_send_message(String(s));
        r.setStart(test.firstChild, 1);
        r.setEnd(test.lastChild, 1);
        __apace_send_message(String(s));
        __apace_send_message(r.cloneContents().textContent);
        const contents = r.extractContents();
        __apace_send_message(contents.textContent);
        __apace_send_message(test.textContent);
        __apace_send_message(String(s));
        r.insertNode(contents);
        __apace_send_message(String(s));
        __apace_send_message(String(s.getRangeAt(0) === r));
    "#
        ),
        [
            "ab  cdef", "AB CDEF", "B CDE", "b  cde", "b  cde", "af", "", "B CDE", "true"
        ]
    );
}

#[test]
fn parsed_documents_and_attribute_roots_do_not_replace_the_native_selection() {
    assert_eq!(
        select(
            "<div id='item'>live</div>",
            r#"
        const s = getSelection();
        s.selectAllChildren(item);
        const xml = new DOMParser().parseFromString('<root><part>other</part></root>', 'application/xml');
        const range = xml.createRange();
        range.selectNodeContents(xml.documentElement);
        __apace_send_message(String(range));
        __apace_send_message(String(range.startContainer.ownerDocument === xml));
        s.setBaseAndExtent(xml.documentElement, 0, xml.documentElement, 1);
        const attr = item.getAttributeNode("id");
        __apace_send_message(String(item.attributes[0] === attr));
        range.selectNodeContents(attr);
        s.setBaseAndExtent(attr, 0, attr, 0);
        __apace_send_message(String(s));
        __apace_send_message(document.body.textContent);
    "#
        ),
        ["other", "true", "true", "live", "live"]
    );
}

#[test]
fn sibling_replacement_keeps_live_boundaries_in_order() {
    assert_eq!(
        select(
            "<div id='p'><b>a</b><b>b</b><b>c</b></div>",
            r#"
            function move(from, to) {
                const children = p.childNodes;
                const points = [0, 1, 2, 3].map(i => {
                    const r = new Range();
                    r.setStart(p, i);
                    return r;
                });
                const inside = document.createRange();
                inside.selectNodeContents(children[from].firstChild);
                getSelection().addRange(points[3]);
                p.replaceChild(children[from], children[to]);
                __apace_send_message(points.map(r => r.startOffset).join(","));
                __apace_send_message([inside.startContainer === p, inside.startOffset,
                    inside.collapsed, getSelection().anchorOffset].join(","));
                getSelection().removeAllRanges();
            }
            move(2, 0);
            p.appendChild(document.createElement("b"));
            move(0, 2);
        "#
        ),
        ["0,0,2,2", "true,2,true,2", "0,0,1,1", "true,0,true,1"]
    );
}

#[test]
fn parsed_subtrees_keep_their_last_owner_after_detachment() {
    assert_eq!(
        select(
            "<div id='target'></div>",
            r#"
            const d = new DOMParser().parseFromString("<root><child><leaf/></child></root>", "application/xml");
            const child = d.documentElement.firstChild, leaf = child.firstChild;
            child.remove();
            __apace_send_message(String(child.ownerDocument === d && leaf.ownerDocument === d));
            d.documentElement.appendChild(child);
            const r = d.createRange();
            r.selectNodeContents(d.documentElement);
            const fragment = r.extractContents();
            child.remove();
            __apace_send_message(String(child.ownerDocument === d && fragment.ownerDocument === d));
            target.appendChild(child);
            child.remove();
            leaf.remove();
            __apace_send_message(String(child.ownerDocument === document && leaf.ownerDocument === document));
            d.documentElement.appendChild(leaf);
            d.documentElement.removeChild(leaf);
            __apace_send_message(String(leaf.ownerDocument === d && leaf.cloneNode().ownerDocument === d));
            d.documentElement.appendChild(leaf);
            r.selectNode(leaf);
            leaf.setAttributeNS("urn:test", "p:key", "original");
            leaf.setAttribute("key", "plain");
            const attr = leaf.getAttributeNodeNS("urn:test", "key");
            document.adoptNode(leaf);
            __apace_send_message(String(r.collapsed && r.startOffset === 0 && leaf.ownerDocument === document));
            leaf.removeAttributeNS("urn:test", "key");
            __apace_send_message([attr.ownerDocument === document, attr.ownerElement === null,
                attr.name, attr.value, leaf.getAttribute("key")].join(","));
        "#
        ),
        [
            "true",
            "true",
            "true",
            "true",
            "true",
            "true,true,p:key,original,plain"
        ]
    );
}

#[test]
fn adopting_an_attached_attr_unlinks_the_original_element() {
    assert_eq!(
        select(
            "<div id='original'></div>",
            r#"
        const el = document.getElementById("original");
        const d = new Document();
        const attr = el.getAttributeNode("id");
        const r = document.createRange();
        r.selectNodeContents(attr);
        __apace_send_message(String(d.adoptNode(attr) === attr && attr.ownerDocument === d));
        __apace_send_message(String(!el.hasAttribute("id") && attr.ownerElement === null));
        __apace_send_message(String(r.startContainer === attr && attr.value === "original"));
        el.id = "new";
        attr.value = "elsewhere";
        __apace_send_message(String(el.id === "new" && el.getAttributeNode("id") !== attr));
    "#
        ),
        ["true", "true", "true", "true"]
    );
}

#[test]
fn reflected_removal_detaches_the_existing_attr_and_preserves_its_value() {
    assert_eq!(
        select(
            "<input id='input'>",
            r#"
        const el = document.getElementById("input");
        for (const name of ["disabled", "hidden", "autofocus"]) {
            el.setAttribute(name, "initial");
            const attr = el.getAttributeNode(name);
            el.setAttribute(name, "latest");
            el[name] = false;
            const detached = attr.ownerElement === null && attr.value === "latest";
            attr.value = "detached";
            const absent = !el.hasAttribute(name) && !el[name];
            el[name] = true;
            __apace_send_message(String(detached && absent && el.getAttributeNode(name) !== attr));
        }
    "#
        ),
        ["true", "true", "true"]
    );
}
