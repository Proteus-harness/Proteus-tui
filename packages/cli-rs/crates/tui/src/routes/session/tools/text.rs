//! Borrowed tool-content labels, with a shared join for transcript and detail views.

use std::borrow::Cow;

use opencode_api::generated::ToolContent;

#[derive(Clone, Copy)]
pub(crate) enum Files {
    Label,
    Omit,
}

pub(super) fn parts(content: &[ToolContent], files: Files) -> impl Iterator<Item = &str> + Clone {
    content.iter().filter_map(move |item| match item {
        ToolContent::Text(text) => Some(text.text.as_str()),
        ToolContent::File(file) if matches!(files, Files::Label) => {
            Some(file.name.as_ref().and_then(Option::as_deref).unwrap_or(&file.uri))
        }
        _ => None,
    })
}

pub(crate) fn joined(content: &[ToolContent], files: Files) -> Cow<'_, str> {
    let mut parts = parts(content, files);
    let Some(first) = parts.next() else { return Cow::Owned(String::new()) };
    let Some(second) = parts.next() else { return Cow::Borrowed(first) };
    // Keep the capacity exact without staging a growing vector of references.
    let bytes = first.len() + second.len() + 1 + parts.clone().map(|part| part.len() + 1).sum::<usize>();
    let mut out = String::with_capacity(bytes);
    out.push_str(first);
    for part in std::iter::once(second).chain(parts) {
        out.push('\n');
        out.push_str(part);
    }
    Cow::Owned(out)
}
