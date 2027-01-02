use super::*;
use tomlook::i18n::Language;

#[derive(Clone, Copy)]
pub(super) enum Field {
    Start,
    End,
    MeetingEnd(NaiveDate),
}

impl Field {
    fn allows(self, minutes: u16) -> bool {
        match self {
            Self::Start => minutes < 1440,
            Self::End => (1..=1440).contains(&minutes),
            Self::MeetingEnd(_) => minutes > 0, // Elapsed duration is checked against the actual instants.
        }
    }
}

pub(super) fn clock(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

fn parse_clock(text: &str) -> Option<u16> {
    let (hours, minutes) = match text.split_once(':') {
        Some(parts) => parts,
        None => text.split_at_checked(text.len().checked_sub(2)?)?,
    };
    if !(1..=2).contains(&hours.len()) || minutes.len() != 2
        || !hours.bytes().chain(minutes.bytes()).all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let hours = hours.parse::<u16>().ok()?;
    let minutes = minutes.parse::<u16>().ok()?;
    (minutes < 60 && (hours < 24 || (hours == 24 && minutes == 0))).then_some(hours * 60 + minutes)
}

#[derive(Default)]
struct Edit {
    focused: bool,
    text: Option<String>,
    error: Option<&'static str>,
    drag_limit: Option<u16>,
}

impl Edit {
    fn pending(&self) -> bool {
        self.focused || self.text.is_some()
    }

    fn input(&mut self, ui: &mut egui::Ui, language: Language, label: &str, field: Field, minutes: u16) -> Option<u16> {
        const FORMAT: &str = "Enter a time such as 930 or 19:00.";
        let offset = if matches!(field, Field::MeetingEnd(_)) { minutes / 1440 * 1440 } else { 0 };
        let caption = ui.label(label);
        let mut text = self.text.clone().unwrap_or_else(|| clock(minutes - offset));
        let mut output = egui::TextEdit::singleline(&mut text).desired_width(54.0).char_limit(6).show(ui);
        let input = output.response.response.labelled_by(caption.id).on_hover_text(language.text(FORMAT));
        if offset > 0 && let Field::MeetingEnd(day) = field {
            ui.label(language.date(day, true));
        }
        if input.gained_focus() {
            output.state.cursor.set_char_range(Some(egui::text::CCursorRange::select_all(&output.galley)));
            output.state.store(ui.ctx(), input.id);
        }
        if input.changed() {
            self.text = Some(text);
            self.error = None;
        }
        if self.focused && !input.has_focus() {
            ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        }
        self.focused = input.has_focus();
        if !self.focused && self.error.is_none() && let Some(text) = &self.text {
            let parsed = parse_clock(text).and_then(|value| offset.checked_add(value))
                .filter(|&value| field.allows(value));
            if parsed.is_none() { self.error = Some(FORMAT); }
            return parsed;
        }
        None
    }

    fn slider(&mut self, ui: &mut egui::Ui, language: Language, label: &str, field: Field, minutes: u16) -> Option<u16> {
        // Keep the same minute-to-pixel mapping throughout an overnight resize.
        let (first, last) = match field {
            Field::Start => (0, 1425),
            Field::End => (15, 1440),
            Field::MeetingEnd(_) => (15, self.drag_limit.unwrap_or(minutes.max(1440).next_multiple_of(15))),
        };
        let mut position = minutes;
        let slider = ui.scope(|ui| {
            let slots = (last - first) / 15 + 1;
            let width = f32::from(slots) / ui.ctx().pixels_per_point() + ui.spacing().interact_size.y;
            ui.spacing_mut().slider_width = ui.spacing().slider_width.max(width.ceil());
            // Decimal smart aim skips quarters. Clamp only edits, not precise existing times.
            ui.add(egui::Slider::new(&mut position, first..=last)
                .clamping(egui::SliderClamping::Edits).smart_aim(false)
                .step_by(15.0).show_value(false).text(label))
        }).inner.on_hover_text(language.text("Use the left and right arrow keys for 15-minute steps."));
        self.drag_limit = slider.is_pointer_button_down_on().then_some(last);
        if slider.interact_pointer_pos().is_some() || (slider.contains_pointer() && ui.input(|i| i.pointer.primary_clicked())) {
            slider.request_focus();
        }
        if slider.has_focus() {
            ui.painter().rect_stroke(slider.rect.expand(2.0), 4.0, ui.visuals().selection.stroke, egui::StrokeKind::Outside);
            let steps = ui.input_mut(|i| i.count_and_consume_key(Modifiers::NONE, Key::ArrowRight) as i32
                - i.count_and_consume_key(Modifiers::NONE, Key::ArrowLeft) as i32);
            if steps != 0 {
                // egui snaps keyboard steps to the grid too. Keep the original minute offset.
                ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
                return u16::try_from(i32::from(minutes) + 15 * steps).ok().filter(|&value| field.allows(value));
            }
        }
        (slider.changed() || (self.error.is_some() && slider.interact_pointer_pos().is_some())).then_some(position)
    }
}

/// Keep only what the user actually typed: focusing End can itself commit a new Start.
#[derive(Default)]
pub(super) struct TimeEdits {
    start: Edit,
    end: Edit,
}

impl TimeEdits {
    fn field(&mut self, field: Field) -> &mut Edit {
        match field {
            Field::Start => &mut self.start,
            Field::End | Field::MeetingEnd(_) => &mut self.end,
        }
    }

    /// Check before and after drawing: a click that commits a field must not approve the dialog.
    pub(super) fn pending(&self) -> bool {
        self.start.pending() || self.end.pending()
    }

    pub(super) fn cancel(&mut self) -> bool {
        let Some(edit) = [&mut self.start, &mut self.end].into_iter()
            .filter(|edit| edit.pending()).max_by_key(|edit| edit.focused)
        else { return false };
        *edit = Edit::default();
        true
    }

    pub(super) fn reject(&mut self, field: Field, minutes: u16, error: &'static str) {
        let edit = self.field(field);
        edit.text = Some(clock(minutes));
        edit.error = Some(error);
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, language: Language, field: Field, minutes: u16) -> Option<u16> {
        let edit = self.field(field);
        let name = if matches!(field, Field::Start) { "Start" } else { "End" };
        let label = language.text(name);
        ui.push_id(name, |ui| {
            let typed = ui.horizontal(|ui| edit.input(ui, language, &label, field, minutes)).inner;
            let proposed = edit.slider(ui, language, &label, field, minutes).or(typed);
            if proposed.is_some() {
                edit.text = None;
                edit.error = None;
                ui.ctx().request_repaint();
            }
            if let Some(error) = edit.error {
                ui.colored_label(ui.visuals().error_fg_color, language.text(error));
            }
            proposed.filter(|&value| value != minutes)
        }).inner
    }
}
