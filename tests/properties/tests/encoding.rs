//! The encoding of an answer, against the library that compresses it and against
//! what the browser said it accepts.

use std::convert::Infallible;

use edger_core::{parse_worker_config, WorkerManifest};
use edger_isolation::static_spa::serve_static_spa_encoded;
use edger_orchestrator::compression::{
    accept_encoding_accepts_compression, accept_encoding_unsatisfied,
};
use http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
use tear_pbt::prelude::*;
use tower::ServiceExt;
use tower_http::compression::CompressionLayer;

const QUALITIES: [&str; 8] = ["0", "0.0", "0.000", "0.001", "0.5", "0.9", "1", "1.000"];

/// One field of `Accept-Encoding`, mostly readable and sometimes not.
fn field() -> Gen<String> {
    let coding = gens::constant_from(vec![
        "gzip", "br", "identity", "*", "gzip", "br", "identity", "x-gzip", "GZip", "BR", "deflate",
        "zstd", "", "g zip", "**",
    ]);
    let mut endings: Vec<String> = QUALITIES.iter().map(|q| format!(";q={q}")).collect();
    endings.extend(
        [
            "",
            "",
            "",
            " ; q=0.5",
            ";Q=0",
            ";q=2",
            ";q=",
            ";q",
            ";",
            ";q=0.0001",
            ";q=0.5;x=1",
            ";x=1",
            ";q =1",
            ";q=-0",
            ";q=.5",
        ]
        .map(String::from),
    );
    let entry = gens::tuple((coding, gens::constant_from(endings)))
        .map(|(coding, ending)| format!("{coding}{ending}"));
    let separator = gens::constant_from(vec![",", ", ", " ,", ",,"]);
    gens::tuple((gens::vec(entry, 0..=4), separator))
        .map(|(entries, separator)| entries.join(separator))
}

/// What the library that compresses the answers does with a page for `headers`.
fn answer_of_the_library(headers: &HeaderMap) -> (StatusCode, bool) {
    let page = tower::service_fn(|_: Request<()>| async {
        let mut page = Response::new("page ".repeat(100));
        page.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        Ok::<_, Infallible>(page)
    });
    let service = tower::ServiceBuilder::new()
        .layer(CompressionLayer::new())
        .service(page);
    let mut request = Request::new(());
    *request.headers_mut() = headers.clone();
    let answer = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(service.oneshot(request))
        .unwrap();
    let compressed = answer.headers().contains_key(header::CONTENT_ENCODING);
    (answer.status(), compressed)
}

/// The server decides by itself whether an answer can be compressed, before the
/// library does. In disagreement, a visit would be refused without a reason or the
/// numbers of the compression would be wrong.
#[tear_pbt::test(runs = 2_000)]
fn the_server_reads_the_accepted_encodings_as_the_library_does() {
    property(gens::vec(field(), 0..=3), |cx, fields| {
        let mut headers = HeaderMap::new();
        for field in &fields {
            headers.append(
                header::ACCEPT_ENCODING,
                HeaderValue::from_str(field).unwrap(),
            );
        }
        let (status, compressed) = answer_of_the_library(&headers);
        if status == StatusCode::NOT_ACCEPTABLE {
            cx.collect("refused");
        }
        if compressed {
            cx.collect("compressed");
        }
        prop_assert_eq!(
            &accept_encoding_unsatisfied(&headers),
            &(status == StatusCode::NOT_ACCEPTABLE)
        );
        prop_assert_eq!(&accept_encoding_accepts_compression(&headers), &compressed);
    })
    .cover("refused", 0.5)
    .cover("compressed", 10.0)
    .check();
}

const ASSET: &str = "assets/app-abc12345.js";

/// A file that was compressed at the install goes out in an encoding that the
/// browser accepts, and in the one that it prefers when both are there.
#[tear_pbt::test(runs = 1_000)]
fn a_stored_file_goes_out_in_an_encoding_that_the_browser_accepts() {
    let quality = || gens::option(gens::constant_from(QUALITIES.to_vec()));
    let turn = gens::usize_range(0..=3);
    let names = gens::tuple((
        gens::constant_from(vec!["br", "BR"]),
        gens::constant_from(vec!["gzip", "GZip"]),
    ));
    property(
        gens::tuple((
            gens::tuple((quality(), quality(), quality(), quality())),
            turn,
            names,
            gens::tuple((gens::bool(), gens::bool())),
        )),
        |cx, ((br, gzip, identity, others), turn, names, (has_br, has_gzip))| {
            let app = tempfile::tempdir().unwrap();
            std::fs::create_dir(app.path().join("assets")).unwrap();
            let write = |name: String, text: &str| std::fs::write(app.path().join(name), text);
            write("index.html".into(), "page").unwrap();
            write(ASSET.into(), "plain").unwrap();
            if has_br {
                write(format!("{ASSET}.br"), "br").unwrap();
            }
            if has_gzip {
                write(format!("{ASSET}.gz"), "gzip").unwrap();
            }
            let mut entries: Vec<String> = [
                (names.0, br),
                (names.1, gzip),
                ("identity", identity),
                ("*", others),
            ]
            .into_iter()
            .filter_map(|(name, quality)| quality.map(|quality| format!("{name};q={quality}")))
            .collect();
            if !entries.is_empty() {
                let turn = turn % entries.len();
                entries.rotate_left(turn);
            }
            let accepted = entries.join(", ");
            let mut config = parse_worker_config(&WorkerManifest::default());
            config.worker_dir = Some(app.path().to_path_buf());
            let answer = serve_static_spa_encoded(ASSET, None, Some(&accepted), &config).unwrap();
            let encoding = answer
                .headers
                .iter()
                .find(|(name, _)| name == "content-encoding")
                .map(|(_, value)| value.as_str());
            let body = answer.body.unwrap();
            prop_assert_eq!(&body.as_ref(), &encoding.unwrap_or("plain").as_bytes());

            let weight = |own: Option<&str>| -> f32 {
                own.or(others)
                    .map_or(0.0, |quality| quality.parse().unwrap())
            };
            let (br, gzip) = (weight(br), weight(gzip));
            if encoding.is_some() {
                cx.collect("compressed");
            }
            match encoding {
                Some("br") => prop_assert!(br > 0.0 && br >= gzip, "{accepted}"),
                Some("gzip") => prop_assert!(gzip > 0.0 && gzip > br, "{accepted}"),
                Some(other) => prop_assert!(false, "{other}"),
                // With both there, a browser that accepts one of them gets it.
                None => prop_assert!(
                    !(has_br && has_gzip) || (br == 0.0 && gzip == 0.0),
                    "{accepted}"
                ),
            }
        },
    )
    .cover("compressed", 10.0)
    .check();
}
