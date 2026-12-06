//! Lists in the details panel: rows of aligned columns ending in a name
//! that is cut short when it does not fit, and how a row stands out.

use eframe::egui::{self, RichText, Ui, WidgetText};

/// How a row of a list stands out: where the vehicle is now in bold, what
/// it has passed dimmed, and stops it skips struck through as well.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Emphasis {
    #[default]
    Plain,
    Current,
    Passed,
    Skipped,
}

impl Emphasis {
    pub fn apply(self, text: RichText) -> RichText {
        match self {
            Self::Plain => text,
            Self::Current => text.strong(),
            Self::Passed => text.weak(),
            Self::Skipped => text.weak().strikethrough(),
        }
    }
}

/// Columns of fixed widths, each as wide as its widest cell, with `spacing`
/// between them. A column empty in every row takes no room.
pub struct Columns<const N: usize> {
    widths: [f32; N],
    spacing: f32,
}

impl<const N: usize> Columns<N> {
    pub fn new(spacing: f32, widths: [f32; N]) -> Self {
        Self { widths, spacing }
    }

    /// The width of the widest of `texts`, for a column of them.
    pub fn widest(ui: &Ui, texts: impl IntoIterator<Item = RichText>) -> f32 {
        texts
            .into_iter()
            .map(|text| text_width(ui, text))
            .fold(0.0, f32::max)
    }

    /// One row, its cells added by `add` from left to right.
    pub fn row(&self, ui: &mut Ui, add: impl FnOnce(&mut Row<'_, N>)) -> egui::Response {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = self.spacing;
            add(&mut Row { ui, columns: self });
        })
        .response
    }
}

/// A row being laid out; see [`Columns::row`].
pub struct Row<'a, const N: usize> {
    ui: &'a mut Ui,
    columns: &'a Columns<N>,
}

impl<const N: usize> Row<'_, N> {
    /// Text as wide as it is, outside any column.
    pub fn label(&mut self, text: RichText) {
        self.ui.label(text);
    }

    /// The cell of column `index`, its text (if any) on the left.
    pub fn cell(&mut self, index: usize, text: Option<RichText>) {
        let width = self.columns.widths[index];
        if width <= 0.0 {
            return;
        }
        let height = self.ui.spacing().interact_size.y;
        self.ui.allocate_ui_with_layout(
            egui::vec2(width, height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(width);
                if let Some(text) = text {
                    ui.label(text);
                }
            },
        );
    }

    /// The rest of the row, cut short with an ellipsis when it does not fit.
    pub fn rest(&mut self, text: impl Into<WidgetText>) {
        self.ui.add(egui::Label::new(text).truncate());
    }

    /// A place's name and town as the rest of the row; see [`place_name`].
    pub fn place(&mut self, name: &str, town: Option<&str>, style: impl Fn(RichText) -> RichText) {
        let name = place_name(self.ui, name, town, style);
        self.rest(name);
    }
}

/// A place's name with its town after it, dimmed, as one text, so the
/// whole is cut short together when it does not fit.
pub fn place_name(
    ui: &Ui,
    name: &str,
    town: Option<&str>,
    style: impl Fn(RichText) -> RichText,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let mut add = |text: RichText| {
        text.append_to(
            &mut job,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::Center,
        );
    };
    add(style(RichText::new(name)));
    if let Some(town) = town {
        add(style(RichText::new(format!(" {town}"))).weak());
    }
    job
}

/// How wide `text` is drawn in this ui's style.
fn text_width(ui: &Ui, text: RichText) -> f32 {
    let galley = WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    galley.size().x
}
