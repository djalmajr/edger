//! The one check that binds a built test artifact to the sources of this
//! checkout. A fixed SHA-256 cannot do it: another Go or Vite build of the same
//! sources gives other bytes.
//!
//! `scripts/build-wasm-fixtures.sh` builds the artifacts and writes, next to
//! each one, `<artifact>.provenance`: one `sha256sum` line for every source and
//! one for the artifact, plus one `build: <command>` line. Here every hash is
//! computed again and the command must be the one below.
//!
//! Included with `#[path]` by each test that runs one of these artifacts, so a
//! single target does not use every item. The tests of the check itself live in
//! `sse_binary_e2e.rs` and `sqld_managed_cli_e2e.rs`.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

pub struct Artifact {
    /// The variable that names the built file.
    pub var: &'static str,
    /// Where the sources are, from the repository root.
    pub dir: &'static str,
    /// Bare names inside `dir`.
    pub sources: &'static [&'static str],
    /// The command that builds it, run in a directory that holds the sources.
    pub build: &'static str,
}

pub const GO_WASM_HTTP: Artifact = Artifact {
    var: "EDGER_GO_WASM_FIXTURE",
    dir: "workers/examples/go-wasm-http",
    sources: &["abi.go", "main.go", "go.mod"],
    build: "GOOS=wasip1 GOARCH=wasm GOTOOLCHAIN=local GOWORK=off GOPROXY=off go build -trimpath -buildvcs=false -buildmode=c-shared -ldflags='-s -w' -o go-wasm-http.wasm .",
};

pub const SSE_GO_WASM: Artifact = Artifact {
    var: "EDGER_GO_WASM_SSE_FIXTURE",
    dir: "workers/examples/sse-go-wasm",
    sources: &["abi.go", "main.go", "go.mod"],
    build: "GOOS=wasip1 GOARCH=wasm GOTOOLCHAIN=local GOWORK=off GOPROXY=off go build -trimpath -buildvcs=false -buildmode=c-shared -ldflags='-s -w' -o sse-go-wasm.wasm .",
};

pub const GO_WASM_CRUD: Artifact = Artifact {
    var: "EDGER_GO_WASM_CRUD_FIXTURE",
    dir: "crates/edger-orchestrator/tests/fixtures/go-wasm-crud",
    sources: &["abi.go", "main.go", "go.mod"],
    build: "GOOS=wasip1 GOARCH=wasm GOTOOLCHAIN=local GOWORK=off GOPROXY=off go build -trimpath -buildvcs=false -buildmode=c-shared -ldflags='-s -w' -o go-wasm-crud.wasm .",
};

/// `backend/index.wasm` inside the ZIP is the `GO_WASM_HTTP` module, which has
/// a record of its own.
pub const GO_WASM_FULLSTACK_ZIP: Artifact = Artifact {
    var: "EDGER_GO_WASM_FULLSTACK_ZIP",
    dir: "workers/examples/go-wasm-fullstack",
    sources: &["index.html", "manifest.yaml", "package.json", "vite.config.mjs"],
    build: "bun node_modules/vite/bin/vite.js build && zip -q -X -r go-wasm-fullstack.zip manifest.yaml dist backend",
};

impl Artifact {
    pub fn source_dir(&self) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(self.dir)
    }

    /// The file named by `var` and its bytes, once the record matches the
    /// sources of this checkout. Anything missing or different is a panic: a
    /// test that needs the artifact never skips.
    pub fn required(&self) -> (PathBuf, Vec<u8>) {
        let var = self.var;
        let path = PathBuf::from(std::env::var_os(var).unwrap_or_else(|| {
            panic!("{var} must name the artifact that scripts/build-wasm-fixtures.sh builds; this test never skips")
        }));
        let bytes = self
            .verify(&path, &self.source_dir())
            .unwrap_or_else(|error| panic!("{var} is not built from these sources: {error}"));
        (path, bytes)
    }

    /// Like [`Artifact::required`], for a Go module.
    pub fn required_module(&self) -> (PathBuf, Vec<u8>) {
        let (path, wasm) = self.required();
        assert!(
            wasm.starts_with(b"\0asm"),
            "{} is not a wasm binary",
            self.var
        );
        assert!(
            wasm.len() > 1 << 20,
            "{} is too small for a real Go build ({} bytes)",
            self.var,
            wasm.len()
        );
        (path, wasm)
    }

    /// Checks `<artifact>.provenance` against `artifact` and the files in
    /// `sources`. A missing, repeated, unexpected or divergent record, another
    /// build command and any extra content are errors. Returns the very bytes
    /// that were hashed, so the caller runs what was checked.
    pub fn verify(&self, artifact: &Path, sources: &Path) -> Result<Vec<u8>, String> {
        let mut manifest_name = artifact.as_os_str().to_owned();
        manifest_name.push(".provenance");
        let manifest_path = PathBuf::from(manifest_name);
        let manifest = fs::read_to_string(&manifest_path).map_err(|error| {
            format!(
                "provenance manifest {} is unreadable: {error}",
                manifest_path.display()
            )
        })?;
        let artifact_name = artifact
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{} has no usable file name", artifact.display()))?;
        let mut names = self.sources.to_vec();
        names.push(artifact_name);
        let recorded = parse(&manifest, &names)?;
        let bytes = fs::read(artifact)
            .map_err(|error| format!("artifact {} is unreadable: {error}", artifact.display()))?;
        for name in names {
            let digest = if name == artifact_name {
                sha256_hex(&bytes)
            } else {
                let source = fs::read(sources.join(name))
                    .map_err(|error| format!("source {name} is unreadable: {error}"))?;
                sha256_hex(&source)
            };
            match recorded.hashes.iter().find(|(known, _)| *known == name) {
                None => return Err(format!("provenance manifest has no line for {name}")),
                Some((_, hash)) if *hash != digest => {
                    return Err(format!(
                        "provenance for {name} diverges: manifest has {hash}, the file hashes to {digest}"
                    ))
                }
                Some(_) => {}
            }
        }
        match recorded.build {
            None => Err("provenance manifest has no `build:` line".to_owned()),
            Some(build) if build != self.build => Err(format!(
                "provenance build command diverges: manifest has `{build}`, the test expects `{}`",
                self.build
            )),
            Some(_) => Ok(bytes),
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Record<'a> {
    build: Option<&'a str>,
    hashes: Vec<(&'a str, &'a str)>,
}

/// Every record at most once and nothing else; only the terminator of the last
/// line is accepted besides them.
fn parse<'a>(text: &'a str, names: &[&str]) -> Result<Record<'a>, String> {
    let mut record = Record {
        build: None,
        hashes: Vec::new(),
    };
    let body = text.strip_suffix('\n').unwrap_or(text);
    if body.is_empty() {
        return Ok(record);
    }
    for (index, line) in body.split('\n').enumerate() {
        let number = index + 1;
        if line.is_empty() {
            return Err(format!("provenance manifest line {number} is blank"));
        }
        if let Some(command) = line.strip_prefix("build: ") {
            if record.build.replace(command).is_some() {
                return Err(format!(
                    "provenance manifest has a duplicate `build:` line (line {number})"
                ));
            }
            continue;
        }
        let hash_and_name = line
            .split_at_checked(64)
            .and_then(|(hash, rest)| Some((hash, rest.strip_prefix("  ")?)))
            .filter(|(hash, name)| {
                hash.bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    && !name.is_empty()
            });
        let Some((hash, name)) = hash_and_name else {
            return Err(format!(
                "provenance manifest line {number} is not `<64 hex>  <name>` or `build: <command>`: `{line}`"
            ));
        };
        if name.contains('/') || name.contains('\\') {
            return Err(format!(
                "provenance manifest line {number} names `{name}` with a path"
            ));
        }
        if !names.contains(&name) {
            return Err(format!(
                "provenance manifest line {number} names unexpected `{name}`"
            ));
        }
        if record.hashes.iter().any(|(known, _)| *known == name) {
            return Err(format!(
                "provenance manifest has a duplicate record for {name} (line {number})"
            ));
        }
        record.hashes.push((name, hash));
    }
    Ok(record)
}
