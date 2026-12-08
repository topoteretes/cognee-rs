//! How configuration is shown without its credentials.
//!
//! One rule, used everywhere configuration is shown (the masked snapshot a
//! binding's `config.get()` returns, and the `Debug` output of
//! [`config_section!`](crate::config_section) structs, `Settings` and the
//! resolved adapter configs):
//!
//! * a **secret** setting that is set ([`secret_is_set`]: not `null`, not
//!   `""`) is replaced by [`REDACTED`]; an unset one shows as itself (`None`,
//!   `""`), since its emptiness reveals nothing;
//! * any **other** value is shown with the credentials embedded in it masked
//!   ([`redact_credentials`]): a URL's password (`postgres://user:pw@host`) and
//!   the value of a password-like `key=value` pair (a URL query parameter or a
//!   libpq keyword DSN such as `host=db password=pw`).

use std::borrow::Cow;
use std::fmt;

use serde_json::Value;

use crate::ConfigValue;

/// The marker that stands in for a secret value wherever configuration is
/// shown.
pub const REDACTED: &str = "***REDACTED***";

/// Whether a secret's value counts as set: anything but `null` and `""`.
/// An unset secret is shown as itself; a set one as [`REDACTED`].
#[must_use]
pub fn secret_is_set(value: &Value) -> bool {
    !(value.is_null() || value.as_str() == Some(""))
}

/// A secret's value as it may be shown: `marker` when it is set
/// ([`secret_is_set`]), the value itself otherwise.
#[must_use]
pub fn mask_secret(value: Value, marker: &str) -> Value {
    if secret_is_set(&value) {
        Value::String(marker.to_string())
    } else {
        value
    }
}

/// `Debug`-formats a secret value without revealing it: the bare [`REDACTED`]
/// marker when it is set ([`secret_is_set`] of its JSON form), its own `Debug`
/// (`None`, `""`) when it is not.
///
/// ```
/// use cognee_config_core::{REDACTED, Redacted};
///
/// assert_eq!(format!("{:?}", Redacted(&"sk-live".to_string())), REDACTED);
/// assert_eq!(format!("{:?}", Redacted(&Some("sk-live".to_string()))), REDACTED);
/// assert_eq!(format!("{:?}", Redacted(&None::<String>)), "None");
/// assert_eq!(format!("{:?}", Redacted(&String::new())), "\"\"");
/// ```
pub struct Redacted<'a, T: ?Sized>(pub &'a T);

impl<T: ConfigValue + fmt::Debug> fmt::Debug for Redacted<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if secret_is_set(&self.0.to_json()) {
            f.write_str(REDACTED)
        } else {
            fmt::Debug::fmt(self.0, f)
        }
    }
}

/// `Debug`-formats a value that is not a secret but may embed one: its own
/// `Debug` (`{:#?}` included) passed through [`redact_credentials`].
///
/// ```
/// use cognee_config_core::CredentialSafe;
///
/// let url = "postgres://cognee:hunter2@db:5432/cognee".to_string();
/// let shown = format!("{:?}", CredentialSafe(&url));
/// assert_eq!(shown, "\"postgres://cognee:***REDACTED***@db:5432/cognee\"");
/// ```
pub struct CredentialSafe<'a, T: ?Sized>(pub &'a T);

impl<T: fmt::Debug + ?Sized> fmt::Debug for CredentialSafe<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rendered = if f.alternate() {
            format!("{:#?}", self.0)
        } else {
            format!("{:?}", self.0)
        };
        f.write_str(&redact_credentials(&rendered))
    }
}

/// `key=value` names whose value is a credential (compared ignoring case).
const SENSITIVE_PARAMS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "sslpassword",
    "secret",
    "client_secret",
    "token",
    "access_token",
    "auth_token",
    "session_token",
    "api_key",
    "apikey",
    "api-key",
];

/// Bytes after which a `key=` may start.
const PARAM_START: &[u8] = b"?&;,({\"' \t\r\n";

/// Where a value scanned from `bytes[start..]` ends: at the first ASCII
/// whitespace, the first `"` that is not escaped (preceded by an odd run of
/// `\\`, as a `Debug` string escape renders a quote inside the value) when
/// `quote_ends` (it is `false` for raw text such as a JSON string value,
/// where a `"` is a literal byte), or the first byte for which `extra_end`
/// holds; `bytes.len()` when none does.
/// Callers add: `/ ? #` for a URL authority (and `'` when an apostrophe
/// opened the URL, then the next URL's scheme, see [`authority_end`]); `&`
/// for a `key=value` that follows `?` or `&` (a query string).
///
/// Sub-delimiters such as `;`, `,`, `)`, `}` and `'` do *not* end a value:
/// RFC 3986 userinfo and libpq values may hold them unencoded, and stopping
/// there let the rest of a password through (`postgres://u:pa;ss@h` was not
/// masked at all, `password=pa;ss` leaked `;ss`). The price is over-masking
/// of `;`-separated strings with no whitespace (`?password=x;sslmode=require`,
/// ADO-style `Password=x;Database=d`): everything up to the next whitespace
/// is masked. Over-masking a display string is the safe direction.
fn scan_value_end(
    bytes: &[u8],
    start: usize,
    quote_ends: bool,
    extra_end: impl Fn(u8) -> bool,
) -> usize {
    let mut backslashes = 0usize;
    for (offset, &b) in bytes[start..].iter().enumerate() {
        let escaped = backslashes % 2 == 1;
        if b.is_ascii_whitespace() || (quote_ends && b == b'"' && !escaped) || extra_end(b) {
            return start + offset;
        }
        backslashes = if b == b'\\' { backslashes + 1 } else { 0 };
    }
    bytes.len()
}

/// Whether the URL whose `://` starts at `sep` was opened by an apostrophe
/// (`'scheme://…`): its authority then also ends at the next `'`, so a
/// single-quoted list with no whitespace (`'a://u@h','b://x:y@z'`) is not
/// scanned as one authority.
fn single_quoted_url(bytes: &[u8], sep: usize) -> bool {
    let scheme_start = scheme_start(bytes, sep);
    scheme_start > 0 && bytes[scheme_start - 1] == b'\''
}

/// Where the scheme of the URL whose `://` starts at `sep` begins: the run of
/// RFC 3986 scheme bytes (alphanumerics, `+`, `-`, `.`) right before `sep`.
fn scheme_start(bytes: &[u8], sep: usize) -> usize {
    bytes[..sep]
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || b"+-.".contains(b)))
        .map_or(0, |p| p + 1)
}

/// Where the authority scanned from `start` to `end` really ends when `end`
/// is the `/` of the *next* URL's `://` (`postgres://u@h,redis://x:y@z`, a
/// list joined without whitespace): at the start of that URL's scheme, so
/// the next URL is matched on its own and its password masked too. `end`
/// itself otherwise, including when the scheme would be empty.
fn authority_end(bytes: &[u8], start: usize, end: usize) -> usize {
    let next_url =
        end > start && bytes[end - 1] == b':' && bytes.get(end..end + 2) == Some(b"//".as_slice());
    if !next_url {
        return end;
    }
    let scheme = scheme_start(bytes, end - 1).max(start);
    if scheme < end - 1 { scheme } else { end }
}

/// Where the authority of a URL really ends when its scan stopped at the
/// whitespace at `end` with no `@` before it (`postgres://u:pa ss@h`, a
/// password holding a space): the end of the look-ahead from `end` when an
/// `@` lies in it, so that userinfo is masked too; `None` otherwise.
///
/// The look-ahead crosses whitespace only. It stops at `/ ? #`, at the next
/// URL's scheme (`… and redis://u@c`), at an unescaped `"` when `quote_ends`
/// (the end of a `Debug` string, so it never reaches into the next field),
/// and at `'` when an apostrophe opened the URL. Python's `redact_url`
/// (`cognee/infrastructure/remote_worker/urls.py:8-23`) masks such a
/// password because `urlsplit` keeps the space in the netloc. The price is
/// over-masking a URL with no userinfo followed by prose holding an `@`
/// before any `/` (`postgres://h:5432 ask me@x` masks `5432 ask me`), the
/// safe direction for a display string.
fn whitespace_authority_end(
    bytes: &[u8],
    end: usize,
    quote_ends: bool,
    quoted: bool,
) -> Option<usize> {
    let mut backslashes = 0usize;
    let mut stop = bytes.len();
    for (offset, &b) in bytes[end..].iter().enumerate() {
        let pos = end + offset;
        let escaped = backslashes % 2 == 1;
        let next_url = b == b':' && bytes.get(pos + 1..pos + 3) == Some(b"//".as_slice());
        if next_url {
            stop = scheme_start(bytes, pos).max(end);
            break;
        }
        if b"/?#".contains(&b) || (quote_ends && b == b'"' && !escaped) || (quoted && b == b'\'') {
            stop = pos;
            break;
        }
        backslashes = if b == b'\\' { backslashes + 1 } else { 0 };
    }
    bytes[end..stop].contains(&b'@').then_some(stop)
}

/// `text` with the credentials embedded in it replaced by [`REDACTED`]:
///
/// * the password of every URL with userinfo: `scheme://user:pw@host` becomes
///   `scheme://user:***REDACTED***@host` (the user name is kept);
/// * the value of every password-like `key=value` pair (`password`, `pwd`,
///   `sslpassword`, `secret`, `token`, `api_key`, …): a URL query parameter
///   (`?sslpassword=pw`) or a libpq keyword DSN (`host=db password=pw`, also
///   `password='p w'`).
///
/// Borrowed unchanged when there is nothing to mask.
///
/// ```
/// use cognee_config_core::redact_credentials;
///
/// assert_eq!(
///     redact_credentials("postgres://u:pw@h/db?sslpassword=x&sslmode=require"),
///     "postgres://u:***REDACTED***@h/db?sslpassword=***REDACTED***&sslmode=require",
/// );
/// assert_eq!(
///     redact_credentials("host=db user=u password='p w' dbname=c"),
///     "host=db user=u password=***REDACTED*** dbname=c",
/// );
/// assert_eq!(redact_credentials("/var/lib/cognee"), "/var/lib/cognee");
/// ```
#[must_use]
pub fn redact_credentials(text: &str) -> Cow<'_, str> {
    redact_credentials_in(text, true)
}

/// [`redact_credentials`], with an unescaped `"` ending a value only when
/// `quote_ends` (`Debug` text); in raw text (a JSON string value) it is a
/// literal byte of the value.
fn redact_credentials_in(text: &str, quote_ends: bool) -> Cow<'_, str> {
    match redact_url_passwords(text, quote_ends) {
        Cow::Borrowed(text) => redact_params(text, quote_ends),
        Cow::Owned(text) => Cow::Owned(redact_params(&text, quote_ends).into_owned()),
    }
}

/// `value` with [`redact_credentials`] applied to every string in it
/// (recursing into arrays and objects; keys are left alone). A string with
/// nothing to mask is kept as it is, so a value without credentials comes back
/// unchanged.
///
/// This is how the masked configuration snapshot shows a non-secret value
/// that may embed a credential, such as a connection URL with a password.
/// A string here is the raw value, not `Debug` text, so a `"` in it is a
/// literal byte (`postgres://u:p"w@h` is masked as a whole password).
///
/// ```
/// use cognee_config_core::redact_json_credentials;
/// use serde_json::json;
///
/// assert_eq!(
///     redact_json_credentials(json!({"url": "postgres://u:pw@h/db", "n": 1})),
///     json!({"url": "postgres://u:***REDACTED***@h/db", "n": 1}),
/// );
/// ```
#[must_use]
pub fn redact_json_credentials(value: Value) -> Value {
    match value {
        Value::String(text) => {
            let masked = match redact_credentials_in(&text, false) {
                Cow::Owned(masked) => Some(masked),
                Cow::Borrowed(_) => None,
            };
            Value::String(masked.unwrap_or(text))
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(redact_json_credentials).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, v)| (key, redact_json_credentials(v)))
                .collect(),
        ),
        other => other,
    }
}

/// Every `scheme://user:password@` password replaced by [`REDACTED`].
fn redact_url_passwords(text: &str, quote_ends: bool) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = text[search..].find("://") {
        let sep = search + found;
        let start = sep + 3;
        let quoted = single_quoted_url(bytes, sep);
        let end = scan_value_end(bytes, start, quote_ends, |b| {
            b"/?#".contains(&b) || (quoted && b == b'\'')
        });
        let mut end = authority_end(bytes, start, end);
        if !bytes[start..end].contains(&b'@')
            && bytes.get(end).is_some_and(u8::is_ascii_whitespace)
            && let Some(extended) = whitespace_authority_end(bytes, end, quote_ends, quoted)
        {
            end = extended;
        }
        search = end.max(start);
        let authority = &text[start..end];
        let Some(at) = authority.rfind('@') else {
            continue;
        };
        let Some(colon) = authority[..at].find(':') else {
            continue;
        };
        if colon + 1 == at {
            continue;
        }
        let buf = out.get_or_insert_with(String::new);
        buf.push_str(&text[copied..start + colon + 1]);
        buf.push_str(REDACTED);
        copied = start + at;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

/// Every password-like `key=value` value replaced by [`REDACTED`].
fn redact_params(text: &str, quote_ends: bool) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let at_boundary = i == 0 || PARAM_START.contains(&bytes[i - 1]);
        let name_len = if at_boundary {
            SENSITIVE_PARAMS.iter().find_map(|name| {
                let n = name.len();
                (bytes.len() > i + n
                    && bytes[i + n] == b'='
                    && bytes[i..i + n].eq_ignore_ascii_case(name.as_bytes()))
                .then_some(n)
            })
        } else {
            None
        };
        let Some(n) = name_len else {
            i += 1;
            continue;
        };
        let value_start = i + n + 1;
        let value_end = if bytes.get(value_start) == Some(&b'\'') {
            // A quoted libpq value: up to and including the closing quote.
            bytes[value_start + 1..]
                .iter()
                .position(|b| *b == b'\'')
                .map_or(bytes.len(), |p| value_start + 1 + p + 1)
        } else {
            // `&` separates a URL query / form-encoded value, where a literal
            // `&` must be percent-encoded; a libpq keyword value may hold it
            // unencoded (`password=pa&ss host=x`), so it ends only there.
            let in_query = i > 0 && b"?&".contains(&bytes[i - 1]);
            scan_value_end(bytes, value_start, quote_ends, |b| in_query && b == b'&')
        };
        if value_end > value_start && &text[value_start..value_end] != REDACTED {
            let buf = out.get_or_insert_with(String::new);
            buf.push_str(&text[copied..value_start]);
            buf.push_str(REDACTED);
            copied = value_end;
        }
        i = value_end.max(i + 1);
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(text),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn secret_is_set_treats_null_and_empty_as_unset() {
        assert!(!secret_is_set(&json!(null)));
        assert!(!secret_is_set(&json!("")));
        assert!(secret_is_set(&json!("x")));
        assert!(secret_is_set(&json!(0)));
        assert_eq!(mask_secret(json!(""), REDACTED), json!(""));
        assert_eq!(mask_secret(json!(null), REDACTED), json!(null));
        assert_eq!(mask_secret(json!("sk"), REDACTED), json!(REDACTED));
    }

    #[test]
    fn redacts_url_passwords() {
        for (input, expected) in [
            (
                "postgres://cognee:hunter2@db:5432/cognee",
                "postgres://cognee:***REDACTED***@db:5432/cognee",
            ),
            (
                "redis://:hunter2@cache:6379/0",
                "redis://:***REDACTED***@cache:6379/0",
            ),
            (
                "a postgres://u:p@h and http://x:y@z/",
                "a postgres://u:***REDACTED***@h and http://x:***REDACTED***@z/",
            ),
            // A password containing `@` and `:`: the last `@` ends userinfo.
            (
                "postgres://u:p:a@ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
        ] {
            assert_eq!(redact_credentials(input), expected, "{input}");
        }
    }

    #[test]
    fn keeps_values_without_credentials() {
        for input in [
            "postgres://cognee@db/cognee",
            "http://localhost:8080/path?x=1",
            "/var/lib/cognee/system",
            "",
            "user:pass without scheme",
            "mytoken=abc",
            "postgres://u:@h/db",
        ] {
            assert!(
                matches!(redact_credentials(input), Cow::Borrowed(s) if s == input),
                "{input}"
            );
        }
    }

    #[test]
    fn redacts_password_like_params() {
        for (input, expected) in [
            (
                "postgres://h/db?sslmode=require&password=pw",
                "postgres://h/db?sslmode=require&password=***REDACTED***",
            ),
            (
                "host=db port=5432 password=pw dbname=c",
                "host=db port=5432 password=***REDACTED*** dbname=c",
            ),
            (
                "host=db PASSWORD='p w' dbname=c",
                "host=db PASSWORD=***REDACTED*** dbname=c",
            ),
            (
                "http://h/v1?api_key=sk-1&token=t",
                "http://h/v1?api_key=***REDACTED***&token=***REDACTED***",
            ),
            // Not after `?`/`&`, so not read as a query string: `&` does not
            // end the value and the rest is over-masked.
            ("api_key=sk-1&token=t", "api_key=***REDACTED***"),
        ] {
            assert_eq!(redact_credentials(input), expected, "{input}");
        }
    }

    /// RFC 3986 userinfo and libpq values may hold sub-delimiters unencoded:
    /// none of them ends the masked password early.
    #[test]
    fn masks_passwords_containing_sub_delimiters() {
        for (input, expected) in [
            (
                "postgres://u:pa;ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            (
                "postgres://u:pa,ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            (
                "postgres://u:pa)ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            (
                "postgres://u:pa}ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            (
                "postgres://u:pa'ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            (
                "postgres://u:pa&ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            ("password=pa;ss host=x", "password=***REDACTED*** host=x"),
            ("password=pa&ss host=x", "password=***REDACTED*** host=x"),
            ("password=pa,ss host=x", "password=***REDACTED*** host=x"),
            ("password=pa)s}s'x host=x", "password=***REDACTED*** host=x"),
        ] {
            assert_eq!(redact_credentials(input), expected, "{input}");
        }
    }

    /// Without whitespace, a `;`-separated string is masked through to its
    /// end: over-masking a display value is the accepted price of not
    /// stopping a password at `;`.
    #[test]
    fn semicolon_separated_values_are_over_masked() {
        assert_eq!(
            redact_credentials("postgres://h/db?password=x;sslmode=require"),
            "postgres://h/db?password=***REDACTED***",
        );
        assert_eq!(
            redact_credentials("Server=h;Password=x;Database=d"),
            "Server=h;Password=***REDACTED***",
        );
    }

    /// In `Debug` text the value still ends at its closing quote, and an
    /// escaped quote inside the password does not end it.
    #[test]
    fn debug_quoted_values_end_at_the_unescaped_quote() {
        let url = "postgres://u:p\"w@h/db".to_string();
        assert_eq!(
            format!("{:?}", CredentialSafe(&url)),
            "\"postgres://u:***REDACTED***@h/db\""
        );
        let dsn = "password=p\"w host=h".to_string();
        assert_eq!(
            format!("{:?}", CredentialSafe(&dsn)),
            "\"password=***REDACTED*** host=h\""
        );
        let fields = Some("password=p\"w".to_string());
        assert_eq!(
            format!("{:?}", CredentialSafe(&fields)),
            "Some(\"password=***REDACTED***\")"
        );
        assert_eq!(
            format!("{:?}", CredentialSafe(&"postgres://u:pw@h")),
            "\"postgres://u:***REDACTED***@h\""
        );
    }

    /// A URL opened by an apostrophe ends at the next one, so a
    /// single-quoted list without whitespace is not read as one authority.
    #[test]
    fn single_quoted_urls_end_at_their_quote() {
        assert_eq!(
            redact_credentials("'postgres://u@h','redis://x:y@z'"),
            "'postgres://u@h','redis://x:***REDACTED***@z'",
        );
    }

    /// URLs joined without whitespace (`,`/`;` lists): the authority scan
    /// of one URL stops at the next URL's scheme, so every password in the
    /// list is masked, not only the first.
    #[test]
    fn every_url_in_a_whitespace_free_list_is_masked() {
        for (input, expected) in [
            (
                "postgres://u@h,redis://x:y@z",
                "postgres://u@h,redis://x:***REDACTED***@z",
            ),
            (
                "redis://h:6379,postgres://u:pw@db/x",
                "redis://h:6379,postgres://u:***REDACTED***@db/x",
            ),
            (
                "postgres://u:a@h;redis://x:y@z",
                "postgres://u:***REDACTED***@h;redis://x:***REDACTED***@z",
            ),
            (
                "postgres://u:a@h,redis://x:y@z",
                "postgres://u:***REDACTED***@h,redis://x:***REDACTED***@z",
            ),
        ] {
            assert_eq!(redact_credentials(input), expected, "{input}");
        }
    }

    /// A password holding a space: the scan stops at the space with no `@`
    /// in sight, so it looks on to the `@` before the next `/ ? #` (Python's
    /// `redact_url`, `cognee/infrastructure/remote_worker/urls.py:8-23`,
    /// keeps the space in `urlsplit`'s netloc and masks it too).
    #[test]
    fn masks_passwords_containing_whitespace() {
        for (input, expected) in [
            (
                "postgres://u:pa ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            ("postgres://u:pa\tss@h", "postgres://u:***REDACTED***@h"),
            (
                "a postgres://u:pa ss@h and http://x:y@z/",
                "a postgres://u:***REDACTED***@h and http://x:***REDACTED***@z/",
            ),
        ] {
            assert_eq!(redact_credentials(input), expected, "{input:?}");
        }
        let url = "postgres://u:pa ss@h/db".to_string();
        assert_eq!(
            format!("{:?}", CredentialSafe(&url)),
            "\"postgres://u:***REDACTED***@h/db\""
        );
        // The look-ahead never crosses a later URL, a `/` or the end of a
        // `Debug` string: no password there, nothing masked.
        for input in [
            "postgres://h:5432 and redis://u@c",
            "postgres://h:5432 /x@y",
            "Foo { url: \"postgres://h:5432 x\", email: \"a@b\" }",
        ] {
            assert!(
                matches!(redact_credentials(input), Cow::Borrowed(s) if s == input),
                "{input}"
            );
        }
    }

    /// A JSON string value is the raw text, where a `"` is a literal byte
    /// of the password (it has no `Debug`-escape meaning), and a space in the
    /// password is masked as in [`redact_credentials`].
    #[test]
    fn json_strings_mask_passwords_with_quotes_or_spaces() {
        for (input, expected) in [
            (
                "postgres://u:pa ss@h/db",
                "postgres://u:***REDACTED***@h/db",
            ),
            ("postgres://u:p\"w@h/db", "postgres://u:***REDACTED***@h/db"),
            ("host=h password=p\"w", "host=h password=***REDACTED***"),
        ] {
            assert_eq!(
                redact_json_credentials(json!({ "url": input })),
                json!({ "url": expected }),
                "{input}"
            );
        }
    }

    #[test]
    fn redacts_credentials_in_json_strings_only_when_needed() {
        let value = json!({
            "url": "postgres://u:pw@h/db",
            "list": ["mysql://a:b@c", 3, null],
            "sqlite": "sqlite:./cognee.db?mode=rwc",
            "flag": true,
        });
        assert_eq!(
            redact_json_credentials(value),
            json!({
                "url": "postgres://u:***REDACTED***@h/db",
                "list": ["mysql://a:***REDACTED***@c", 3, null],
                "sqlite": "sqlite:./cognee.db?mode=rwc",
                "flag": true,
            })
        );
    }

    /// Applied to `Debug` output, the escaping of a string does not let the
    /// password through.
    #[test]
    fn credential_safe_masks_debug_output() {
        let url = Some("postgres://u:hunter2@db/c?password=pw2".to_string());
        for shown in [
            format!("{:?}", CredentialSafe(&url)),
            format!("{:#?}", CredentialSafe(&url)),
        ] {
            assert!(!shown.contains("hunter2"), "{shown}");
            assert!(!shown.contains("pw2"), "{shown}");
            assert!(shown.starts_with("Some("), "{shown}");
        }
        assert_eq!(format!("{:?}", CredentialSafe(&7u32)), "7");
    }

    #[test]
    fn redacted_shows_unset_values_as_themselves() {
        assert_eq!(format!("{:?}", Redacted(&String::new())), "\"\"");
        assert_eq!(format!("{:?}", Redacted(&None::<String>)), "None");
        assert_eq!(
            format!("{:?}", Redacted(&Some(String::new()))),
            "Some(\"\")"
        );
        assert_eq!(format!("{:?}", Redacted(&"x".to_string())), REDACTED);
    }
}
