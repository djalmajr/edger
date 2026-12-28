//! What a text for the operator may say about the disk of the server.

/// The text without the folders of the server: `.../index.ts:2:9` for
/// `file:///srv/apps/shop/index.ts:2:9`, as in the stack of an error. `None` when
/// that is not certain, and then the text is not to be shown.
///
/// Two forms say where a path ends: a `file://` address, which has no space, and a
/// path between quotes. Each one has to end in the name of a file, because the last
/// part of another path can be the name of a user. No other slash may be in the
/// text, because it can be of a second path. The answer is never longer.
pub fn without_server_folders(text: &str) -> Option<String> {
    if !has_server_path(text) {
        return Some(text.to_owned());
    }
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    let mut before = None;
    while let Some(first) = rest.chars().next() {
        let taken = match path_at(before, rest) {
            Some(path) => {
                kept.push_str("...");
                kept.push_str(file_of(path)?);
                path.len()
            }
            None if matches!(first, '/' | '\\') => return None,
            None => {
                kept.push(first);
                first.len_utf8()
            }
        };
        before = rest[..taken].chars().last();
        rest = &rest[taken..];
    }
    Some(kept)
}

/// The path that starts here and has a certain end.
fn path_at(before: Option<char>, text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(b"file://"))
    {
        let end = text.find(|ch: char| ch.is_whitespace() || "'\"`()<>,;".contains(ch));
        return Some(&text[..end.unwrap_or(text.len())]);
    }
    let quote = before.filter(|ch| "'\"`".contains(*ch))?;
    let starts = bytes.first() == Some(&b'/') || bytes.get(1..3) == Some(br":\");
    let end = starts.then(|| text.find(quote)).flatten()?;
    Some(&text[..end])
}

fn has_server_path(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "file://",
        "/users/",
        "/home/",
        "/var/",
        "/tmp/",
        "\\users\\",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// `/index.ts:2:9`, or nothing when the last part has not the form of a file, or
/// when what comes before it is shorter than the three dots that replace it.
fn file_of(path: &str) -> Option<&str> {
    let slash = path.rfind(['/', '\\']).filter(|slash| *slash >= 3)?;
    let (stem, extension) = path[slash + 1..].split(':').next()?.rsplit_once('.')?;
    let known = [
        "cjs", "css", "html", "js", "json", "jsx", "mjs", "mts", "ts", "tsx", "wasm",
    ];
    let is_file = !stem.is_empty() && known.contains(&extension.to_ascii_lowercase().as_str());
    is_file.then_some(&path[slash..])
}

#[cfg(test)]
mod tests {
    use super::without_server_folders;

    #[test]
    fn only_the_folders_of_the_server_go() {
        for (text, shown) in [
            (
                "    at handler (file:///data/apps/shop/index.ts:2:9)",
                "    at handler (.../index.ts:2:9)",
            ),
            (
                "at file:///data/a.js:7:1\n at FILE:///data/%20b/c.JS,file:///d/e.ts",
                "at .../a.js:7:1\n at .../c.JS,.../e.ts",
            ),
            (
                "ENOENT: open '/home/ana maria/app/data.json'",
                "ENOENT: open '.../data.json'",
            ),
            (
                r#"it's in "C:\Users\Ana Maria\main.ts:1""#,
                r#"it's in "...\main.ts:1""#,
            ),
            (
                "'/tmp/a.ts' copied to '/srv/ana maria/b.ts'",
                "'.../a.ts' copied to '.../b.ts'",
            ),
            // Nothing of the server.
            ("profile: ready em ação", "profile: ready em ação"),
            (
                "GET 'https://example.com/a.js'",
                "GET 'https://example.com/a.js'",
            ),
            ("'/shop/fail' and '", "'/shop/fail' and '"),
        ] {
            assert_eq!(
                without_server_folders(text).as_deref(),
                Some(shown),
                "{text}"
            );
        }
    }

    #[test]
    fn a_path_without_a_certain_end_is_not_shown() {
        for text in [
            "ENOENT: open /home/ana maria/app/data.json",
            "ENOENT: open '/home/ana maria/app/data.json",
            "it's in /var/lib/x.ts and it's gone",
            r"at C:\Users\Ana Maria\main.ts:1",
            "https://example.com/tmp/a.js",
            "from=/tmp/a/b.ts",
            // The last part can be a user, a key or a folder.
            "home is '/home/ana.maria'",
            "found '/home/ana/.ssh/id_rsa'",
            "file:///home/ana maria/app.ts",
            "in '/tmp/'",
            // One of them is enough, in any folder.
            "at file:///data/a.js:7:1 from /home/ana",
            "Cannot rename file:///data/a.ts to /data/ana/a.ts.bak",
            "'/tmp/ana maria/app.ts' copied to /srv/ana maria/app.ts",
            r"'/tmp/app.ts' copied to D:\ana\app.ts",
            "'/tmp/app.ts' copied to '/srv/ana'",
            // Shorter than what would replace it.
            "'/tmp/a.ts' '/a.js'",
            "'/tmp/a.ts' '/d/a.js'",
        ] {
            assert_eq!(without_server_folders(text), None, "{text}");
        }
    }

    #[test]
    fn the_answer_is_never_longer_and_does_not_change_the_second_time() {
        for text in [
            "'/tmp/a.ts'",
            "file:///a.ts ",
            "`/var/a.js:1`",
            "'/tmp/a.ts' '/de/b.ts'",
        ] {
            let text = text.repeat(300);
            let shown = without_server_folders(&text).unwrap();
            assert!(shown.len() <= text.len());
            assert_eq!(without_server_folders(&shown).as_deref(), Some(&*shown));
        }
    }

    #[test]
    fn a_text_made_of_quotes_costs_little() {
        let started = std::time::Instant::now();
        let text = format!("{}/tmp/", "'/\"".repeat(100_000));
        assert_eq!(without_server_folders(&text), None);
        assert!(started.elapsed().as_secs() < 5);
    }
}
