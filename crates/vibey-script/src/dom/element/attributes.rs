//! Element attributes and reflected HTML attributes.

use apace_dom::{LocalName, NodeId, QualName};
use boa_engine::{Context, JsResult, JsValue};

use crate::dom::{dom_ctx, js_str, this_node_id, to_rust_string};
use crate::state::DomCtx;

/// Construct a `QualName` for an attribute (no namespace)
pub(crate) fn attr_name(local: &str) -> QualName {
    QualName::new(None, markup5ever::ns!(), LocalName::from(local))
}

// === Attribute helpers ===

pub(crate) fn read_attr(ctx: &DomCtx, node_id: NodeId, name: &str) -> Option<String> {
    let doc = ctx.doc.borrow();
    let node = doc.get_node(node_id)?;
    let element = node.element_data()?;
    element
        .attrs()
        .iter()
        .find(|attr| &*attr.name.local == name)
        .map(|attr| attr.value.clone())
}

pub(crate) fn write_attr(ctx: &DomCtx, node_id: NodeId, name: &str, value: &str) {
    let mut doc = ctx.doc.borrow_mut();
    doc.mutate().set_attribute(node_id, attr_name(name), value);
}

pub(super) fn clear_attr(ctx: &DomCtx, node_id: NodeId, name: &str) {
    let mut doc = ctx.doc.borrow_mut();
    doc.mutate().clear_attribute(node_id, attr_name(name));
}

pub(super) fn attr_getter(name: &str, this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    Ok(js_str(&read_attr(&ctx, node_id, name).unwrap_or_default()))
}

pub(super) fn attr_setter(
    name: &str,
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let value = to_rust_string(args.first().unwrap_or(&JsValue::undefined()), context)?;
    write_attr(&ctx, node_id, name, &value);
    Ok(JsValue::undefined())
}

// === Attributes ===

pub(super) fn get_attribute(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let name = to_rust_string(args.first().unwrap_or(&JsValue::undefined()), context)?
        .to_ascii_lowercase();
    match read_attr(&ctx, node_id, &name) {
        Some(value) => Ok(js_str(&value)),
        None => Ok(JsValue::null()),
    }
}

/// Snapshot qualified names as well as values so JS can keep a single Attr
/// wrapper per namespace and local name, including for parsed attributes.
pub(super) fn attribute_entries(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    use boa_engine::object::builtins::JsArray;
    let ctx = dom_ctx(context)?;
    let doc = ctx.doc.borrow();
    let mut entries = Vec::new();
    if let Some(el) = doc
        .get_node(this_node_id(this)?)
        .and_then(|node| node.element_data())
    {
        for attr in el.attrs() {
            let name = &attr.name;
            let prefix = name.prefix.as_deref().unwrap_or_default();
            entries.push(JsValue::from(JsArray::from_iter(
                [
                    js_str(&name.ns),
                    js_str(prefix),
                    js_str(&name.local),
                    js_str(&attr.value),
                ],
                context,
            )));
        }
    }
    Ok(JsArray::from_iter(entries, context).into())
}

// Called only by the attribute bootstrap after namespace validation.
pub(super) fn write_attribute_ns(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let id = this_node_id(this)?;
    let [ns, prefix, local, value] = args else {
        return Ok(JsValue::undefined());
    };
    let mut name = crate::dom::qual_name_ns(
        &to_rust_string(local, context)?,
        &to_rust_string(ns, context)?,
    );
    if !prefix.is_null() {
        name.prefix = Some(markup5ever::Prefix::from(to_rust_string(prefix, context)?));
    }
    if name.ns == markup5ever::ns!() && &*name.local == "popover" {
        let value = (!value.is_null())
            .then(|| to_rust_string(value, context))
            .transpose()?;
        let close = ctx
            .doc
            .borrow_mut()
            .mutate()
            .write_script_popover_attribute(id, value.as_deref());
        return Ok(JsValue::from(close));
    }
    if value.is_null() {
        ctx.doc.borrow_mut().mutate().clear_attribute(id, name);
    } else {
        let value = to_rust_string(value, context)?;
        ctx.doc
            .borrow_mut()
            .mutate()
            .set_attribute(id, name, &value);
    }
    Ok(JsValue::undefined())
}

pub(super) fn set_attribute(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let name = to_rust_string(args.first().unwrap_or(&JsValue::undefined()), context)?
        .to_ascii_lowercase();
    let value = to_rust_string(args.get(1).unwrap_or(&JsValue::undefined()), context)?;
    write_attr(&ctx, node_id, &name, &value);
    Ok(JsValue::undefined())
}

pub(super) fn has_attribute(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let name = to_rust_string(args.first().unwrap_or(&JsValue::undefined()), context)?
        .to_ascii_lowercase();
    Ok(JsValue::from(read_attr(&ctx, node_id, &name).is_some()))
}

// === Reflected DOM properties ===

pub(super) fn get_media(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    attr_getter("media", this, context)
}

pub(super) fn set_media(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    attr_setter("media", this, args, context)
}

pub(super) fn get_id(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let _ = args;
    attr_getter("id", this, context)
}
pub(super) fn set_id(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    attr_setter("id", this, args, context)
}

pub(super) fn get_class_name(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let _ = args;
    attr_getter("class", this, context)
}
pub(super) fn set_class_name(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    attr_setter("class", this, args, context)
}

/// `HTMLStyleElement.disabled` / `HTMLLinkElement.disabled` control the
/// disabled flag of the element's associated stylesheet rather than (only) a
/// content attribute.
fn is_stylesheet_owner_tag(tag: &LocalName) -> bool {
    matches!(&**tag, "style" | "link")
}

pub(super) fn get_disabled(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    if element_local_name(&ctx, node_id).is_some_and(|tag| is_stylesheet_owner_tag(&tag)) {
        return Ok(JsValue::from(ctx.doc.borrow().stylesheet_disabled(node_id)));
    }
    Ok(JsValue::from(
        read_attr(&ctx, node_id, "disabled").is_some(),
    ))
}

pub(super) fn set_disabled(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let disabled = args.first().map(JsValue::to_boolean).unwrap_or(false);
    if let Some(tag) = element_local_name(&ctx, node_id) {
        if is_stylesheet_owner_tag(&tag) {
            ctx.doc
                .borrow_mut()
                .set_stylesheet_disabled(node_id, disabled);
            if &*tag == "style" {
                return Ok(JsValue::undefined());
            }
        }
    }
    if disabled {
        write_attr(&ctx, node_id, "disabled", "");
    } else {
        clear_attr(&ctx, node_id, "disabled");
    }
    Ok(JsValue::undefined())
}

pub(super) fn get_hidden(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    Ok(JsValue::from(read_attr(&ctx, node_id, "hidden").is_some()))
}

pub(super) fn set_hidden(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let hidden = args.first().map(JsValue::to_boolean).unwrap_or(false);
    if hidden {
        write_attr(&ctx, node_id, "hidden", "");
    } else {
        clear_attr(&ctx, node_id, "hidden");
    }
    Ok(JsValue::undefined())
}

// === `width`/`height` (`unsigned long` reflected content attributes) ===
//
// Only the elements whose `width`/`height` content attributes are reflected as
// numbers by their IDL interface (`HTMLCanvasElement`, `HTMLImageElement`, ...)
// get the reflected property. A canvas defaults to its 300x150 bitmap size.

fn element_local_name(ctx: &DomCtx, node_id: NodeId) -> Option<LocalName> {
    let doc = ctx.doc.borrow();
    let element = doc.get_node(node_id)?.element_data()?;
    Some(element.name.local.clone())
}

fn dimension_attr_default(tag: &LocalName, attr: &str) -> Option<u32> {
    match &**tag {
        "canvas" => Some(if attr == "width" { 300 } else { 150 }),
        "img" | "video" | "iframe" | "embed" | "object" => Some(0),
        _ => None,
    }
}

/// Parse a reflected `unsigned long` content attribute (HTML "rules for parsing
/// non-negative integers"), falling back to `default` on a missing/invalid value
fn parse_unsigned_long_attr(value: Option<String>, default: u32) -> u32 {
    value
        .as_deref()
        .map(str::trim)
        .and_then(|value| {
            let value = value.strip_prefix('+').unwrap_or(value);
            let digits: &str = value
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or("");
            digits.parse::<u32>().ok()
        })
        .filter(|value| *value <= 2147483647)
        .unwrap_or(default)
}

fn dimension_getter(attr: &str, this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let Some(tag) = element_local_name(&ctx, node_id) else {
        return Ok(JsValue::undefined());
    };
    let Some(default) = dimension_attr_default(&tag, attr) else {
        return Ok(JsValue::undefined());
    };
    let value = parse_unsigned_long_attr(read_attr(&ctx, node_id, attr), default);
    Ok(JsValue::from(value))
}

fn dimension_setter(
    attr: &str,
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ctx = dom_ctx(context)?;
    let node_id = this_node_id(this)?;
    let Some(tag) = element_local_name(&ctx, node_id) else {
        return Ok(JsValue::undefined());
    };
    let Some(default) = dimension_attr_default(&tag, attr) else {
        // Not a reflected attribute on this element: behave like a plain
        // expando property so `div.width = x` still round-trips.
        if let Some(obj) = this.as_object() {
            obj.create_data_property_or_throw(
                boa_engine::JsString::from(attr),
                args.first().cloned().unwrap_or_default(),
                context,
            )?;
        }
        return Ok(JsValue::undefined());
    };
    // WebIDL `unsigned long` conversion: ToNumber, then modulo 2^32; values
    // outside the (0, 2^31) range fall back to the default
    let number = args
        .first()
        .unwrap_or(&JsValue::undefined())
        .to_number(context)?;
    let value = if number.is_finite() {
        let value = number.trunc().rem_euclid(4294967296.0) as u32;
        if value > 2147483647 { default } else { value }
    } else {
        0
    };
    write_attr(&ctx, node_id, attr, &value.to_string());
    Ok(JsValue::undefined())
}

pub(super) fn get_width(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    dimension_getter("width", this, context)
}
pub(super) fn set_width(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    dimension_setter("width", this, args, context)
}
pub(super) fn get_height(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    dimension_getter("height", this, context)
}
pub(super) fn set_height(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    dimension_setter("height", this, args, context)
}
