//! Placeholders for content on its way: rune-kit's pulsing bars at the content's size, so what
//! sits below doesn't move when it arrives. A screen reader hears the placeholder as a progress
//! bar named "Loading", as it heard the spinner before; the bars themselves are hidden from it.

use rune::{El, col, row};
use rune_kit::{Kit, Skeleton};

/// A text box's, number field's or picker's height in a dialog (rune-kit's field box).
pub const CONTROL: f32 = 28.0;

/// The width of a value's bar: a short word or two.
const VALUE: f32 = 96.0;

/// The width of a label's bar.
const LABEL: f32 = 56.0;

/// `body` as the placeholder keyed `key`, a progress bar named "Loading" (a dialog names it
/// with what it reads, by giving its own `.label`).
pub fn loading(key: impl Into<String>, body: El) -> El {
    body.key(key.into())
        .role("progressbar")
        .label(rune::labels::label(rune::Label::Loading))
}

/// A value's bar, in the line a value's text takes.
pub fn value(k: &Kit) -> El {
    row()
        .h(k.ty.ui.line_height)
        .center_y()
        .child(Skeleton::new().width(VALUE).build(k))
}

/// A label's bar, as tall as the small text an inspector label is in.
pub fn label(k: &Kit) -> El {
    Skeleton::new().size(LABEL, k.ty.small.line_height).build(k)
}

/// A label's bar in a dialog's 16 point heading line, as a field's label or "Disks" takes.
pub fn heading(k: &Kit) -> El {
    row().h(16.0).center_y().child(label(k))
}

/// A full-width bar `h` tall, for a chart, a button or a row.
pub fn block(h: f32, k: &Kit) -> El {
    Skeleton::new().height(h).build(k)
}

/// `n` of `item` down the page, `gap` apart: entries of a list, rows of a form.
pub fn rows(n: usize, gap: f32, item: impl Fn() -> El) -> El {
    (0..n).fold(col().w_full().gap(gap), |c, _| c.child(item()))
}

/// A dialog field: its label's bar over a control `w` wide, or as wide as the field.
pub fn field(w: Option<f32>, k: &Kit) -> El {
    // rune-kit's `Field`: the label's line 8 points over its control.
    let control = match w {
        Some(w) => Skeleton::new().size(w, CONTROL),
        None => Skeleton::new().height(CONTROL),
    };
    col()
        .w_full()
        .gap(8.0)
        .child(heading(k))
        .child(control.build(k))
}
