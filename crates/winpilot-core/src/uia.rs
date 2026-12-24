//! UI Automation helpers: reading element properties, walking the tree, acting through patterns.

use anyhow::{Result, anyhow};
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_R8, VariantClear};
use windows::core::Interface;

pub struct Node {
    pub name: String,
    pub ctype: i32,
    pub automation_id: String,
    pub enabled: bool,
    pub offscreen: bool,
    pub password: bool,
    pub rect: RECT,
    /// Read from a cache request: `value` reads the cached Value first.
    pub cached: bool,
    /// Vertical scroll position in percent when only part of the content shows. Only from a cache request.
    pub scroll: Option<f64>,
}

pub fn node(e: &IUIAutomationElement) -> Result<Node> {
    unsafe {
        Ok(Node {
            name: e.CurrentName().map(|b| b.to_string()).unwrap_or_default(),
            ctype: e.CurrentControlType()?.0,
            automation_id: e.CurrentAutomationId().map(|b| b.to_string()).unwrap_or_default(),
            enabled: e.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true),
            offscreen: e.CurrentIsOffscreen().map(|b| b.as_bool()).unwrap_or(false),
            password: e.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(false),
            rect: e.CurrentBoundingRectangle().unwrap_or_default(),
            cached: false,
            scroll: None,
        })
    }
}

/// Like [`node`], from properties fetched by [`walk_cached`]: no calls into the app.
fn cached_node(e: &IUIAutomationElement) -> Result<Node> {
    unsafe {
        Ok(Node {
            name: e.CachedName().map(|b| b.to_string()).unwrap_or_default(),
            ctype: e.CachedControlType()?.0,
            automation_id: e.CachedAutomationId().map(|b| b.to_string()).unwrap_or_default(),
            enabled: e.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true),
            offscreen: e.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false),
            password: e.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false),
            rect: e.CachedBoundingRectangle().unwrap_or_default(),
            cached: true,
            scroll: cached_scroll(e),
        })
    }
}

/// The cached vertical scroll position, if the element scrolls and shows only part of its content.
fn cached_scroll(e: &IUIAutomationElement) -> Option<f64> {
    if cached_bool(e, UIA_IsScrollPatternAvailablePropertyId) != Some(true)
        || cached_bool(e, UIA_ScrollVerticallyScrollablePropertyId) != Some(true)
    {
        return None;
    }
    let num = |id| cached_variant(e, id, |v| unsafe { (v.Anonymous.Anonymous.vt == VT_R8).then(|| v.Anonymous.Anonymous.Anonymous.dblVal) });
    let view = num(UIA_ScrollVerticalViewSizePropertyId)?;
    let pct = num(UIA_ScrollVerticalScrollPercentPropertyId)?;
    (view > 0.0 && view < 99.5 && pct >= 0.0).then_some(pct)
}

/// Builds a cache request for everything a walk reads, over the control-view subtree. With
/// `onscreen_only` the app leaves out off-screen controls and everything under them, which is far
/// faster for long lists (only the visible rows come back).
pub fn tree_request(auto: &IUIAutomation, onscreen_only: bool) -> Result<IUIAutomationCacheRequest> {
    unsafe {
        let r = auto.CreateCacheRequest()?;
        for id in [
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_ValueValuePropertyId,
            UIA_IsValuePatternAvailablePropertyId,
            UIA_IsScrollPatternAvailablePropertyId,
            UIA_ScrollVerticallyScrollablePropertyId,
            UIA_ScrollVerticalViewSizePropertyId,
            UIA_ScrollVerticalScrollPercentPropertyId,
        ] {
            r.AddProperty(id)?;
        }
        r.SetTreeScope(TreeScope_Subtree)?;
        let control_view = auto.ControlViewCondition()?;
        if onscreen_only {
            let onscreen = auto.CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))?;
            r.SetTreeFilter(&auto.CreateAndCondition(&control_view, &onscreen)?)?;
        } else {
            r.SetTreeFilter(&control_view)?;
        }
        Ok(r)
    }
}

/// Depth-first walk like [`walk`], but the whole subtree and its properties come from one cache
/// request, which is far faster for big windows. Returns None if the app doesn't support it.
pub fn walk_cached(
    request: &IUIAutomationCacheRequest,
    root: &IUIAutomationElement,
    max_nodes: usize,
    mut visit: impl FnMut(&IUIAutomationElement, &Node, usize) -> bool,
) -> Option<usize> {
    let root = unsafe { root.BuildUpdatedCache(request).ok()? };
    let mut stack: Vec<(IUIAutomationElement, usize)> = vec![(root, 0)];
    let mut seen = 0;
    while let Some((e, depth)) = stack.pop() {
        if seen >= max_nodes {
            break;
        }
        seen += 1;
        let Ok(n) = cached_node(&e) else { continue };
        if !visit(&e, &n, depth) {
            continue;
        }
        let Ok(kids) = (unsafe { e.GetCachedChildren() }) else { continue };
        let count = unsafe { kids.Length() }.unwrap_or(0).min(2000);
        for i in (0..count).rev() {
            if let Ok(c) = unsafe { kids.GetElement(i) } {
                stack.push((c, depth + 1));
            }
        }
    }
    Some(seen)
}

pub fn type_name(id: i32) -> &'static str {
    const NAMES: [&str; 41] = [
        "Button", "Calendar", "CheckBox", "ComboBox", "Edit", "Hyperlink", "Image", "ListItem",
        "List", "Menu", "MenuBar", "MenuItem", "ProgressBar", "RadioButton", "ScrollBar", "Slider",
        "Spinner", "StatusBar", "Tab", "TabItem", "Text", "ToolBar", "ToolTip", "Tree", "TreeItem",
        "Custom", "Group", "Thumb", "DataGrid", "DataItem", "Document", "SplitButton", "Window",
        "Pane", "Header", "HeaderItem", "Table", "TitleBar", "Separator", "SemanticZoom", "AppBar",
    ];
    usize::try_from(id - 50000).ok().and_then(|i| NAMES.get(i).copied()).unwrap_or("Control")
}

/// Control types worth listing even without a name.
pub fn is_interactive(id: i32) -> bool {
    matches!(
        type_name(id),
        "Button" | "CheckBox" | "ComboBox" | "Edit" | "Hyperlink" | "ListItem" | "MenuItem"
            | "RadioButton" | "Slider" | "Spinner" | "TabItem" | "TreeItem" | "Document"
            | "SplitButton" | "DataItem"
    )
}

/// Controls that text is typed into.
pub fn takes_text(id: i32) -> bool {
    id == UIA_EditControlTypeId.0 || id == UIA_DocumentControlTypeId.0 || id == UIA_ComboBoxControlTypeId.0
}

fn has_text_value(id: i32) -> bool {
    matches!(type_name(id), "Edit" | "Document" | "ComboBox" | "Spinner")
}

fn pattern<T: Interface>(e: &IUIAutomationElement, id: UIA_PATTERN_ID) -> Option<T> {
    unsafe { e.GetCurrentPatternAs::<T>(id).ok() }
}

/// A cached property, if it was fetched and holds a value of the expected kind.
fn cached_variant<R>(e: &IUIAutomationElement, id: UIA_PROPERTY_ID, read: impl FnOnce(&VARIANT) -> Option<R>) -> Option<R> {
    let mut v = unsafe { e.GetCachedPropertyValue(id).ok()? };
    let out = read(&v);
    unsafe {
        let _ = VariantClear(&mut v);
    }
    out
}

fn cached_bool(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<bool> {
    cached_variant(e, id, |v| unsafe {
        (v.Anonymous.Anonymous.vt == VT_BOOL).then(|| v.Anonymous.Anonymous.Anonymous.boolVal.as_bool())
    })
}

fn cached_string(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<String> {
    cached_variant(e, id, |v| unsafe {
        (v.Anonymous.Anonymous.vt == VT_BSTR).then(|| v.Anonymous.Anonymous.Anonymous.bstrVal.to_string())
    })
}

/// Short text content of an edit/document control, or None.
pub fn value(e: &IUIAutomationElement, n: &Node, max_chars: usize) -> Option<String> {
    if n.password || !has_text_value(n.ctype) {
        return None;
    }
    if n.cached
        && cached_bool(e, UIA_IsValuePatternAvailablePropertyId) == Some(true)
        && let Some(text) = cached_string(e, UIA_ValueValuePropertyId)
    {
        return Some(clip(&text, max_chars));
    }
    let text = if let Some(v) = pattern::<IUIAutomationValuePattern>(e, UIA_ValuePatternId) {
        unsafe { v.CurrentValue().ok().map(|b| b.to_string()) }
    } else if let Some(t) = pattern::<IUIAutomationTextPattern>(e, UIA_TextPatternId) {
        unsafe { t.DocumentRange().and_then(|r| r.GetText(max_chars as i32 + 1)).ok().map(|b| b.to_string()) }
    } else {
        None
    }?;
    Some(clip(&text, max_chars))
}

pub fn clip(s: &str, max_chars: usize) -> String {
    let flat = s.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\\n");
    if flat.chars().count() > max_chars {
        format!("{}…", flat.chars().take(max_chars).collect::<String>())
    } else {
        flat
    }
}

/// Depth-first walk of the control view. `visit(element, node, depth)` returns whether to descend.
pub fn walk(
    walker: &IUIAutomationTreeWalker,
    root: &IUIAutomationElement,
    max_nodes: usize,
    mut visit: impl FnMut(&IUIAutomationElement, &Node, usize) -> bool,
) -> usize {
    let mut stack: Vec<(IUIAutomationElement, usize)> = vec![(root.clone(), 0)];
    let mut seen = 0;
    while let Some((e, depth)) = stack.pop() {
        if seen >= max_nodes {
            break;
        }
        seen += 1;
        let Ok(n) = node(&e) else { continue };
        if !visit(&e, &n, depth) {
            continue;
        }
        let mut kids = Vec::new();
        let mut child = unsafe { walker.GetFirstChildElement(&e).ok() };
        while let Some(c) = child {
            child = unsafe { walker.GetNextSiblingElement(&c).ok() };
            kids.push(c);
            if kids.len() > 2000 {
                break;
            }
        }
        for c in kids.into_iter().rev() {
            stack.push((c, depth + 1));
        }
    }
    seen
}

/// How an element was activated.
pub enum Pressed {
    Done(&'static str),
    NeedsClick,
}

/// Activates an element through the first pattern it supports, without touching the mouse.
pub fn press(e: &IUIAutomationElement) -> Result<Pressed> {
    unsafe {
        if let Some(p) = pattern::<IUIAutomationInvokePattern>(e, UIA_InvokePatternId) {
            p.Invoke()?;
            return Ok(Pressed::Done("invoked"));
        }
        if let Some(p) = pattern::<IUIAutomationTogglePattern>(e, UIA_TogglePatternId) {
            p.Toggle()?;
            return Ok(Pressed::Done("toggled"));
        }
        if let Some(p) = pattern::<IUIAutomationSelectionItemPattern>(e, UIA_SelectionItemPatternId) {
            p.Select()?;
            return Ok(Pressed::Done("selected"));
        }
        if let Some(p) = pattern::<IUIAutomationExpandCollapsePattern>(e, UIA_ExpandCollapsePatternId) {
            if p.CurrentExpandCollapseState()? == ExpandCollapseState_Collapsed {
                p.Expand()?;
                return Ok(Pressed::Done("expanded"));
            }
            p.Collapse()?;
            return Ok(Pressed::Done("collapsed"));
        }
    }
    Ok(Pressed::NeedsClick)
}

/// The current value, unclipped. None if it has no value.
pub fn raw_value(e: &IUIAutomationElement) -> Option<String> {
    let p = pattern::<IUIAutomationValuePattern>(e, UIA_ValuePatternId)?;
    unsafe { p.CurrentValue() }.ok().map(|b| b.to_string())
}

/// Replaces an element's whole value without the keyboard. Err if it has no writable value.
pub fn set_value(e: &IUIAutomationElement, text: &str) -> Result<()> {
    let p = pattern::<IUIAutomationValuePattern>(e, UIA_ValuePatternId)
        .ok_or_else(|| anyhow!("this control has no settable value; use replace=false to type instead"))?;
    unsafe {
        if p.CurrentIsReadOnly()?.as_bool() {
            return Err(anyhow!("this control is read-only"));
        }
        p.SetValue(&windows::core::BSTR::from(text))?;
    }
    Ok(())
}
