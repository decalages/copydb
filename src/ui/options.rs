//! Shared pieces for forms.

use gpui_kit::{
    component::{
        IndexPath,
        input::InputState,
        select::{SelectItem, SelectState},
    },
    *,
};

/// A choice in a `Select`.
#[derive(Clone)]
pub struct Choice<T> {
    pub title: SharedString,
    pub value: T,
}

impl<T: Clone + PartialEq + 'static> SelectItem for Choice<T> {
    type Value = T;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &T {
        &self.value
    }
}

pub type Choices<T> = SelectState<Vec<Choice<T>>>;

pub fn choices<T: Clone + PartialEq + 'static>(
    items: impl IntoIterator<Item = (impl Into<SharedString>, T)>,
    selected: Option<&T>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Choices<T>> {
    let items: Vec<Choice<T>> =
        items.into_iter().map(|(title, value)| Choice { title: title.into(), value }).collect();
    let index = items.iter().position(|item| Some(&item.value) == selected).map(IndexPath::new);
    cx.new(|cx| SelectState::new(items, index, window, cx))
}

pub fn text_input(
    value: impl Into<SharedString>,
    placeholder: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<InputState> {
    let (value, placeholder) = (value.into(), placeholder.into());
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

/// The trimmed content of an input.
pub fn text_of(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_string()
}

pub fn thousands(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push('\u{202f}');
        }
        out.push(digit);
    }
    out
}

pub fn file_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut size = bytes as f64 / 1000.;
    let mut unit = 0;
    while size >= 1000. && unit < UNITS.len() - 1 {
        size /= 1000.;
        unit += 1;
    }
    if size < 10. && unit > 0 { format!("{size:.1} {}", UNITS[unit]) } else { format!("{size:.0} {}", UNITS[unit]) }
}

/// "1 table", "2 tables".
pub fn count(number: usize, noun: &str) -> String {
    if number == 1 { format!("1 {noun}") } else { format!("{} {noun}s", thousands(number as u64)) }
}

#[cfg(test)]
mod tests {
    // Not a glob: gpui exports a `test` macro of its own.
    use super::{count, file_size, thousands};

    #[test]
    fn formats_numbers() {
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1234567), "1\u{202f}234\u{202f}567");
        assert_eq!(file_size(16_384), "16 KB");
        assert_eq!(file_size(2_500_000), "2.5 MB");
        assert_eq!(count(1, "table"), "1 table");
    }
}
