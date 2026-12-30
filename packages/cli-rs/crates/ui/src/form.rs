//! Shared form validation and answer rules.

use std::collections::HashMap;

use indexmap::IndexMap;
use opencode_api_types::js::number_to_string;
use opencode_api_types::{
    FormField, FormOption, FormValue, FormWhen, FormWhenOp, FormWhenValue, SessionMessageShellExit,
};
use opencode_util::time::{self, Date};
/// A choice row: an option, or Yes and No for a boolean (`FormRow`).
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub value: FormValue,
    pub label: String,
    pub description: Option<String>,
}

/// The field's key; an unknown field without one has an empty key.
pub fn key(field: &FormField) -> &str {
    field.key()
}

pub fn title(field: &FormField) -> Option<&str> {
    field.title()
}

pub fn description(field: &FormField) -> Option<&str> {
    field.description()
}

pub fn required(field: &FormField) -> bool {
    field.required() == Some(true)
}

/// A length used only for comparing a string answer with its UTF-16 bounds.
fn length_for_bounds(text: &str, min: Option<i64>, max: Option<i64>) -> Option<i64> {
    if min.is_none() && max.is_none() {
        return None;
    }
    if text.len() >= 256 {
        // A UTF-16 code unit accounts for at most three UTF-8 bytes (a
        // four-byte scalar takes two units), and never fewer than one.
        let low = text.len().div_ceil(3) as i64;
        let high = text.len() as i64;
        // When each comparison has the same result across this interval,
        // either endpoint gives the exact validation outcome.
        if min.is_none_or(|min| min <= low || min > high) && max.is_none_or(|max| max >= high || max < low) {
            return Some(low);
        }
        // Each UTF-8 lead contributes one unit; a four-byte lead adds one
        // more. A 64-byte group fits the accumulator without overflow.
        let (groups, rest) = text.as_bytes().as_chunks::<64>();
        let units = |bytes: &[u8]| {
            usize::from(
                bytes.iter().fold(0u8, |sum, &byte| sum + u8::from(byte & 0xc0 != 0x80) + u8::from(byte >= 0xf0)),
            )
        };
        return Some((groups.iter().map(|group| units(group)).sum::<usize>() + units(rest)) as i64);
    }
    Some(text.encode_utf16().count() as i64)
}

#[cfg(test)]
mod string_length_bound_tests {
    use super::*;
    use opencode_api_types::FormStringField;

    #[test]
    fn validation_counts_utf16_only_when_the_bounds_are_ambiguous() {
        let text = "界🧪".repeat(150);
        let units = 450;
        let bytes = 1050;
        assert_eq!(text.len(), bytes as usize);
        assert_eq!(length_for_bounds(&text, None, None), None);
        assert_eq!(length_for_bounds(&text, Some(349), Some(bytes)), Some(350));
        assert_eq!(length_for_bounds(&text, Some(units), Some(units)), Some(units));
        assert_eq!(length_for_bounds(&text, Some(351), Some(348)), Some(units));
        assert_eq!(length_for_bounds(&"🧪".repeat(63), Some(125), Some(126)), Some(126));
    }

    #[test]
    fn string_length_errors_keep_their_order_and_do_not_hide_other_rules() {
        let text = FormValue::String("界🧪".repeat(150));
        let bound = |min_length, max_length| {
            FormField::String(FormStringField { min_length, max_length, ..Default::default() })
        };
        assert_eq!(
            validate(&bound(Some(1051), Some(1)), Some(&text)).as_deref(),
            Some("Must be at least 1051 characters")
        );
        assert_eq!(
            validate(&bound(Some(450), Some(449)), Some(&text)).as_deref(),
            Some("Must be at most 449 characters")
        );
        let typed = FormField::String(FormStringField { pattern: Some("^ready$".into()), ..Default::default() });
        assert_eq!(validate(&typed, Some(&text)).as_deref(), Some("Must match pattern: ^ready$"));
    }
}

pub fn conditions(field: &FormField) -> &[FormWhen] {
    field.when().unwrap_or_default()
}

pub fn is_answer(field: &FormField) -> bool {
    !matches!(field, FormField::External(_))
}

pub fn label(field: &FormField) -> String {
    match (title(field), field) {
        (Some(title), _) => title.to_owned(),
        (None, FormField::External(field)) => field.url.clone(),
        (None, field) => key(field).to_owned(),
    }
}

pub fn number(value: &Option<SessionMessageShellExit>) -> Option<f64> {
    match value {
        Some(SessionMessageShellExit::Number(value)) => Some(*value),
        _ => None,
    }
}

/// `formInitialValues`: the defaults, and the custom text of a string default that is not an option.
pub fn initial_values(fields: &[FormField]) -> (IndexMap<String, FormValue>, HashMap<String, String>) {
    let answers = fields
        .iter()
        .filter_map(|field| {
            let value = match field {
                FormField::String(field) => field.default.clone().map(FormValue::String),
                FormField::Number(field) => number(&field.default).map(FormValue::Number),
                FormField::Integer(field) => number(&field.default).map(FormValue::Number),
                FormField::Boolean(field) => field.default.map(FormValue::Bool),
                FormField::Multiselect(field) => field.default.clone().map(FormValue::Array),
                FormField::External(_) | FormField::Unknown(_) => None,
            };
            Some((key(field).to_owned(), value?))
        })
        .collect();
    let custom = fields
        .iter()
        .filter_map(|field| {
            let FormField::String(field) = field else { return None };
            let (Some(options), Some(true), Some(default)) = (&field.options, field.custom, &field.default) else {
                return None;
            };
            if options.iter().any(|option| option.value == *default) {
                return None;
            }
            Some((field.key.clone(), default.clone()))
        })
        .collect();
    (answers, custom)
}

/// `formTextual`: a number, an integer, or a string without options takes typed text.
pub fn textual(field: Option<&FormField>) -> bool {
    match field {
        Some(FormField::Number(_) | FormField::Integer(_)) => true,
        Some(FormField::String(field)) => field.options.is_none(),
        _ => false,
    }
}

/// `formCustom`: whether a choice field offers "Type your own answer".
pub fn custom(field: Option<&FormField>) -> bool {
    match field {
        Some(FormField::String(field)) => field.options.is_some() && field.custom == Some(true),
        Some(FormField::Multiselect(field)) => field.custom == Some(true),
        _ => false,
    }
}

const BOOLEAN_LABELS: [&str; 2] = ["Yes", "No"];

fn choices(field: Option<&FormField>) -> &[FormOption] {
    match field {
        Some(FormField::Multiselect(field)) => &field.options,
        Some(FormField::String(field)) => field.options.as_deref().unwrap_or_default(),
        _ => &[],
    }
}

/// Number of configured rows, without constructing their display strings.
pub fn configured_row_count(field: Option<&FormField>) -> usize {
    if matches!(field, Some(FormField::Boolean(_))) { BOOLEAN_LABELS.len() } else { choices(field).len() }
}

/// Only the selected answer, not the label or descriptions of its neighbors.
pub fn configured_row_value(field: Option<&FormField>, index: usize) -> Option<FormValue> {
    if matches!(field, Some(FormField::Boolean(_))) {
        return (index < BOOLEAN_LABELS.len()).then_some(FormValue::Bool(index == 0));
    }
    choices(field).get(index).map(|option| FormValue::String(option.value.clone()))
}

pub fn rows(field: Option<&FormField>) -> Vec<Row> {
    if matches!(field, Some(FormField::Boolean(_))) {
        return BOOLEAN_LABELS
            .into_iter()
            .enumerate()
            .map(|(index, label)| Row {
                value: FormValue::Bool(index == 0),
                label: label.to_owned(),
                description: None,
            })
            .collect();
    }
    choices(field)
        .iter()
        .map(|option| Row {
            value: FormValue::String(option.value.clone()),
            label: option.label.clone(),
            description: option.description.clone(),
        })
        .collect()
}

/// `formSelected`: the row of the current answer, the custom row for a custom string, else the first.
pub fn selected_row(field: Option<&FormField>, value: Option<&FormValue>) -> usize {
    let (Some(field), Some(value)) = (field, value) else { return 0 };
    match value {
        FormValue::Bool(value) if matches!(field, FormField::Boolean(_)) => usize::from(!*value),
        FormValue::String(value) => {
            let options = choices(Some(field));
            options
                .iter()
                .position(|option| option.value == *value)
                .unwrap_or_else(|| if custom(Some(field)) { options.len() } else { 0 })
        }
        _ => 0,
    }
}

/// `formValidateValue`: why `value` is not a valid answer, if it is not.
pub fn validate(field: &FormField, value: Option<&FormValue>) -> Option<String> {
    let required = required(field);
    let Some(value) = value else { return required.then(|| "Answer required".to_owned()) };
    let empty = match value {
        FormValue::String(text) => text.is_empty(),
        FormValue::Array(items) => items.is_empty(),
        _ => false,
    };
    if required && empty {
        if matches!(field, FormField::Multiselect(_)) {
            return Some("Select at least one option".to_owned());
        }
        return Some("Answer required".to_owned());
    }
    match field {
        FormField::String(field) => {
            let FormValue::String(text) = value else { return Some("Expected text".to_owned()) };
            if let Some(length) = length_for_bounds(text, field.min_length, field.max_length) {
                if let Some(min) = field.min_length.filter(|min| length < *min) {
                    return Some(format!("Must be at least {min} characters"));
                }
                if let Some(max) = field.max_length.filter(|max| length > *max) {
                    return Some(format!("Must be at most {max} characters"));
                }
            }
            // Patterns use Rust regex syntax.
            if let Some(pattern) = &field.pattern {
                match regex::Regex::new(pattern) {
                    Ok(regex) if !regex.is_match(text) => {
                        return Some(format!("Must match pattern: {pattern}"));
                    }
                    Ok(_) => {}
                    Err(_) => return Some(format!("Invalid pattern: {pattern}")),
                }
            }
            use opencode_api_types::FormStringFieldFormat as Format;
            let format = match &field.format {
                Some(Format::Email) if !email(text) => Some("Expected an email address".to_owned()),
                Some(Format::Uri) => match opencode_api_types::js::parse_url(text) {
                    Err(error @ opencode_api_types::js::UrlError::NonAsciiHost(_)) => Some(error.to_string()),
                    Err(_) => Some("Expected a URL".to_owned()),
                    Ok(_) => None,
                },
                Some(Format::Date) if !date(text) => Some("Expected a date (YYYY-MM-DD)".to_owned()),
                Some(Format::DateTime) if !date_time(text) => Some("Expected a date and time".to_owned()),
                _ => None,
            };
            if format.is_some() {
                return format;
            }
            let known = |options: &[FormOption]| options.iter().any(|option| option.value == *text);
            if let Some(options) = &field.options
                && field.custom != Some(true)
                && !known(options)
            {
                return Some("Select an available option".to_owned());
            }
            None
        }
        FormField::Number(_) | FormField::Integer(_) => {
            let FormValue::Number(value) = value.clone() else { return Some("Expected a number".to_owned()) };
            if !value.is_finite() {
                return Some("Expected a number".to_owned());
            }
            let (minimum, maximum) = match field {
                FormField::Number(field) => (number(&field.minimum), number(&field.maximum)),
                FormField::Integer(field) => (number(&field.minimum), number(&field.maximum)),
                _ => (None, None),
            };
            if matches!(field, FormField::Integer(_)) && value.fract() != 0.0 {
                return Some("Expected an integer".to_owned());
            }
            if let Some(minimum) = minimum.filter(|minimum| value < *minimum) {
                return Some(format!("Must be at least {}", number_to_string(minimum)));
            }
            if let Some(maximum) = maximum.filter(|maximum| value > *maximum) {
                return Some(format!("Must be at most {}", number_to_string(maximum)));
            }
            None
        }
        FormField::Boolean(_) => (!matches!(value, FormValue::Bool(_))).then(|| "Expected yes or no".to_owned()),
        FormField::Multiselect(field) => {
            let FormValue::Array(items) = value else { return Some("Expected selections".to_owned()) };
            let count = items.len() as i64;
            if let Some(min) = field.min_items.filter(|min| count < *min) {
                return Some(format!("Select at least {min}"));
            }
            if let Some(max) = field.max_items.filter(|max| count > *max) {
                return Some(format!("Select at most {max}"));
            }
            let known = |item: &String| field.options.iter().any(|option| option.value == *item);
            if field.custom != Some(true) && !items.iter().all(known) {
                return Some("Select only available options".to_owned());
            }
            None
        }
        FormField::External(_) | FormField::Unknown(_) => None,
    }
}

fn option_label<'a>(options: &'a [FormOption], value: &'a str) -> &'a str {
    options.iter().find(|option| option.value == value).map_or(value, |option| option.label.as_str())
}

/// `formDisplayValue`: the answer as the review shows it, with option labels.
pub fn display_value(field: &FormField, value: Option<&FormValue>, empty_multiselect: &str) -> String {
    let Some(value) = value else { return String::new() };
    // The review doesn't use choice descriptions or render the chooser's rows.
    match value {
        FormValue::Array(items) => match items.as_slice() {
            [] => empty_multiselect.to_owned(),
            [item] => option_label(choices(Some(field)), item).to_owned(),
            items => {
                let options = choices(Some(field));
                items.iter().map(|item| option_label(options, item)).collect::<Vec<_>>().join(", ")
            }
        },
        FormValue::String(value) => option_label(choices(Some(field)), value).to_owned(),
        FormValue::Bool(value) if matches!(field, FormField::Boolean(_)) => {
            BOOLEAN_LABELS[usize::from(!*value)].to_owned()
        }
        value => value_text(value),
    }
}

pub fn toggle_multiselect(value: Option<&FormValue>, item: &str) -> Vec<String> {
    let mut values = array(value);
    match values.iter().position(|value| value == item) {
        Some(index) => {
            values.remove(index);
        }
        None => values.push(item.to_owned()),
    }
    values
}

/// `formSetMultiselectCustom`: replaces the previous custom text among the selections with `next`.
pub fn set_multiselect_custom(value: Option<&FormValue>, previous: Option<&str>, next: &str) -> Vec<String> {
    let mut values = array(value);
    if let Some(index) = previous
        .filter(|previous| !previous.is_empty())
        .and_then(|previous| values.iter().position(|value| value == previous))
    {
        values.remove(index);
    }
    if !next.is_empty() && !values.iter().any(|value| value == next) {
        values.push(next.to_owned());
    }
    values
}

pub fn array(value: Option<&FormValue>) -> Vec<String> {
    match value {
        Some(FormValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

/// `String(value)` for a scalar answer.
pub fn value_text(value: &FormValue) -> String {
    match value {
        FormValue::String(text) => text.clone(),
        FormValue::Number(number) => number_to_string(*number),
        FormValue::Bool(value) => value.to_string(),
        FormValue::Array(items) => items.join(","),
        FormValue::Unknown(value) => value.to_string(),
    }
}

pub fn email(text: &str) -> bool {
    let mut parts = text.splitn(2, '@');
    let (Some(local), Some(domain)) = (parts.next(), parts.next()) else { return false };
    let plain = |part: &str| !part.is_empty() && !part.contains(char::is_whitespace) && !part.contains('@');
    // `[^\s@]+\.[^\s@]+`: some dot with text on both sides.
    plain(local)
        && plain(domain)
        && domain.char_indices().any(|(index, c)| c == '.' && index > 0 && index + 1 < domain.len())
}

pub fn date(text: &str) -> bool {
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped && Date::parse(text).is_some()
}

/// What `new Date(text)` accepts, for the ISO shapes forms use.
pub fn date_time(text: &str) -> bool {
    time::parse_rfc3339(text).is_some()
        || ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S"]
            .iter()
            .any(|format| time::parse(text, format).is_some())
        || Date::parse(text).is_some()
}

/// `field.when`: every condition holds on the answers of the fields before it that show.
pub fn active(field: &FormField, answers: &HashMap<String, FormValue>) -> bool {
    active_with(field, |key| answers.get(key))
}

fn active_with<'a>(field: &FormField, answer: impl Fn(&str) -> Option<&'a FormValue>) -> bool {
    conditions(field).iter().all(|when| {
        let Some(value) = answer(&when.key) else { return false };
        let hit = match value {
            FormValue::Array(items) => matches!(&when.value, FormWhenValue::String(want) if items.contains(want)),
            value => equal_when(value, &when.value),
        };
        if when.op == FormWhenOp::Eq { hit } else { !hit }
    })
}

pub fn equal_when(value: &FormValue, want: &FormWhenValue) -> bool {
    match (value, want) {
        (FormValue::String(a), FormWhenValue::String(b)) => a == b,
        (FormValue::Number(a), FormWhenValue::Number(b)) => a == b,
        (FormValue::Bool(a), FormWhenValue::Bool(b)) => a == b,
        _ => false,
    }
}

/// The fields that show for `answers`, in order. External fields always show; unknown kinds never do.
pub fn visible_fields(fields: &[FormField], answers: &IndexMap<String, FormValue>) -> Vec<FormField> {
    visible_field_refs(fields, answers).into_iter().cloned().collect()
}

/// Borrow the visible schema without copying options or previously seen answers.
pub fn visible_field_refs<'a>(fields: &'a [FormField], answers: &IndexMap<String, FormValue>) -> Vec<&'a FormField> {
    visible_field_iter(fields, answers).collect()
}

/// Visit visible form fields lazily; a lookup can stop at the selected position.
pub fn visible_field_iter<'a, 'b>(
    fields: &'a [FormField],
    answers: &'b IndexMap<String, FormValue>,
) -> impl Iterator<Item = &'a FormField> + use<'a, 'b> {
    let mut seen: HashMap<&str, &FormValue> = HashMap::new();
    fields.iter().filter(move |&field| {
        if matches!(field, FormField::Unknown(_)) {
            return false;
        }
        if matches!(field, FormField::External(_)) {
            return true;
        }
        let shows = active_with(field, |key| seen.get(key).copied());
        if shows && let Some(value) = answers.get(key(field)) {
            seen.insert(key(field), value);
        }
        shows
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_and_selection_use_the_first_matching_option() {
        let option = |value: &str, label: &str| FormOption {
            value: value.to_owned(),
            label: label.to_owned(),
            description: None,
        };
        let field = FormField::Multiselect(opencode_api_types::FormMultiselectField {
            options: vec![option("one", "Первый"), option("one", "Duplicate"), option("two", "")],
            custom: Some(true),
            ..Default::default()
        });
        let answer = FormValue::Array(vec!["one".to_owned(), "mine".to_owned(), "two".to_owned(), "one".to_owned()]);
        assert_eq!(display_value(&field, Some(&answer), "(none)"), "Первый, mine, , Первый");
        assert_eq!(display_value(&field, Some(&FormValue::Array(vec![])), "(none)"), "(none)");
        assert_eq!(selected_row(Some(&field), Some(&FormValue::String("one".to_owned()))), 0);
        assert_eq!(selected_row(Some(&field), Some(&FormValue::String("mine".to_owned()))), 3);
        assert_eq!(selected_row(Some(&field), Some(&answer)), 0);

        let boolean = FormField::Boolean(Default::default());
        for (index, row) in rows(Some(&boolean)).iter().enumerate() {
            assert_eq!(selected_row(Some(&boolean), Some(&row.value)), index);
            assert_eq!(display_value(&boolean, Some(&row.value), "(none)"), row.label);
        }
    }
}
