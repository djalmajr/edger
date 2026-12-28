//! What a text for the operator may say about the disk of the server.

/// Leaves only the name of the file, with its line and column, of each path that
/// starts in a folder of the server.
pub fn without_server_folders(value: &str) -> String {
    let mut kept = String::with_capacity(value.len());
    let mut rest = value;
    while !rest.is_empty() {
        let quote = kept.chars().last().filter(|ch| "'\"`".contains(*ch));
        // A path between quotes can have spaces in it.
        let quoted = quote
            .and_then(|quote| rest.find(quote))
            .filter(|end| starts_a_path(rest) && is_server_path(&rest[..*end]));
        let end = quoted.unwrap_or_else(|| {
            rest.find(|ch: char| ch.is_whitespace() || "'\"`()[]{}<>,;".contains(ch))
                .unwrap_or(rest.len())
        });
        let (word, after) = rest.split_at(end);
        if is_server_path(word) {
            kept.push_str(&file_of(word));
        } else {
            kept.push_str(word);
        }
        let next = after.chars().next().map_or(0, char::len_utf8);
        kept.push_str(&after[..next]);
        rest = &after[next..];
    }
    kept
}

/// An apostrophe is not a quote: what comes after an opening one is the path itself.
fn starts_a_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let scheme = bytes.get(..5);
    bytes.first() == Some(&b'/')
        || scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"file:"))
        || bytes.get(1..3) == Some(br":\")
}

fn is_server_path(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    ["file:", "/users/", "/home/", "/var/", "/tmp/", "\\users\\"]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// `index.ts:2:9` of `file:///srv/apps/shop/index.ts:2:9`. The last part is kept
/// only when it has the form of a file: it can be a folder, or the name of a user.
fn file_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    let is_file = name
        .split(':')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(stem, extension)| {
            !stem.is_empty()
                && [
                    "cjs", "css", "html", "js", "json", "jsx", "mjs", "mts", "ts", "tsx", "wasm",
                ]
                .contains(&extension.to_ascii_lowercase().as_str())
        });
    if is_file {
        format!("[path]/{name}")
    } else {
        "[path]".into()
    }
}

#[cfg(test)]
mod tests {
    use super::without_server_folders;

    #[test]
    fn the_folders_of_the_server_go_and_the_rest_of_the_text_stays() {
        for (message, shown) in [
            (
                "Error: planned failure\n    at handler (file:///data/apps/shop/index.ts:2:9)\n    at file:///data/apps/shop/lib/a.js:7:1",
                "Error: planned failure\n    at handler ([path]/index.ts:2:9)\n    at [path]/a.js:7:1",
            ),
            (
                "ENOENT: open '/home/ana maria/app/data.json'",
                "ENOENT: open '[path]/data.json'",
            ),
            ("cannot read /tmp/edger-1/x", "cannot read [path]"),
            // The last part can be a user, a key or a folder.
            ("home is /home/ana.maria", "home is [path]"),
            ("found /home/ana/.ssh/id_rsa", "found [path]"),
            (r"C:\Users\Ana\app\main.ts:1", "[path]/main.ts:1"),
            (
                "from=/tmp/a/b.ts,FILE:///VAR/lib/c.JS;",
                "[path]/b.ts,[path]/c.JS;",
            ),
            ("it's in /var/lib/x and it's gone", "it's in [path] and it's gone"),
            ("GET /shop/fail: não há ação", "GET /shop/fail: não há ação"),
        ] {
            assert_eq!(without_server_folders(message), shown, "{message}");
        }
    }
}
