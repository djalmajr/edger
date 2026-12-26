//! Values of a package repeated in a message.

use std::borrow::Cow;

/// Longest value of a package that a refusal repeats, in characters. Escaped,
/// each one may take ten bytes, and the message still stays below 2 KB.
const MAX_QUOTED_CHARS: usize = 160;

/// `value`, or its start and an ellipsis when it is longer than
/// `MAX_QUOTED_CHARS`. Call it before the escape of `{:?}`.
pub fn shortened(value: &str) -> Cow<'_, str> {
    if value.chars().nth(MAX_QUOTED_CHARS).is_none() {
        return Cow::Borrowed(value);
    }
    let start = value.chars().take(MAX_QUOTED_CHARS - 1);
    Cow::Owned(start.chain(['\u{2026}']).collect())
}
