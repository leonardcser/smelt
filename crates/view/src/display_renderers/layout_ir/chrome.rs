use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_ir_style(
    out: &mut LineBuilder,
    child: &LayoutIr,
    spec: &protocol::SpanStyle,
    width: u16,
    row_start: usize,
    row_count: usize,
    gutter: Option<&GutterSpec>,
    inline_options: &InlineOptions,
    measured_child: &MeasuredLayout,
) -> u16 {
    out.save_style();
    out.apply_span_style(spec);
    let rows = render_layout_ir_range(
        out,
        child,
        measured_child,
        width,
        row_start,
        row_count,
        gutter,
        inline_options,
    );
    out.pop_style();
    rows
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_ir_panel(
    out: &mut LineBuilder,
    child: &LayoutIr,
    spec: &PanelSpec,
    width: u16,
    row_start: usize,
    row_count: usize,
    gutter: Option<&GutterSpec>,
    inline_options: &InlineOptions,
    measured_child: &MeasuredLayout,
) -> u16 {
    let child_width = panel_child_width(width, spec.padding);
    let child_rows = measured_child.rows();
    let total = child_rows.saturating_add(usize::from(spec.padding.saturating_mul(2)));
    let end = row_start.saturating_add(row_count).min(total);
    let panel_bg = panel_background(out, &spec.style);
    let pad_text = " ".repeat(spec.padding as usize);
    let child_panel_start = usize::from(spec.padding);
    let child_panel_end = child_panel_start.saturating_add(child_rows);
    let requested_child_start = row_start.max(child_panel_start);
    let requested_child_end = end.min(child_panel_end);
    let child_render = (requested_child_start < requested_child_end).then(|| {
        let child_row_start = requested_child_start.saturating_sub(child_panel_start);
        let child_row_count = requested_child_end.saturating_sub(requested_child_start);
        let (buf, line_count) = out.nested(child_width, |col| {
            render_layout_ir_range(
                col,
                child,
                measured_child,
                child_width,
                child_row_start,
                child_row_count,
                None,
                inline_options,
            );
        });
        (buf, line_count, child_row_start)
    });
    let mut rows = 0u16;

    for panel_row in row_start..end {
        if let Some(gutter) = gutter {
            out.print_gutter(&gutter.text);
        }
        let child_row = child_render.as_ref().and_then(|(buf, count, start)| {
            let row = panel_row
                .checked_sub(child_panel_start)?
                .checked_sub(*start)?;
            (row < *count).then_some((buf, row))
        });
        render_panel_row(
            out,
            child_row,
            child_width,
            &spec.style,
            panel_bg,
            &pad_text,
        );
        rows = rows.saturating_add(1);
    }
    rows
}

pub(super) fn panel_child_width(width: u16, padding: u16) -> u16 {
    width.saturating_sub(padding.saturating_mul(2)).max(1)
}

/// The panel fill: the background of `style.bg`, else of `style.hl_group`,
/// else the terminal default.
pub(super) fn panel_background(
    out: &LineBuilder,
    style: &protocol::SpanStyle,
) -> smelt_core::style::Color {
    let theme = out.theme();
    style
        .bg
        .as_deref()
        .and_then(|name| theme.get(name).bg)
        .or_else(|| {
            style
                .hl_group
                .as_deref()
                .and_then(|group| theme.resolve(intern(group)).bg)
        })
        .unwrap_or(smelt_core::style::Color::Reset)
}
