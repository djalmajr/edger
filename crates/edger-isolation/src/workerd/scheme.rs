//! The scheme of the visitor in `request.url` (EDG-230).
//!
//! An app gets `http://` unless the socket of its process names a header that
//! says another scheme, and a `wrangler.json` cannot name one. So workerd turns
//! the file of EdgeR into its own format (`compile --config-only`, a Cap'n Proto
//! message with the `Config` of its `workerd.capnp`), and EdgeR fills that field
//! in. Nothing else changes, and whatever does not look as expected gives `None`:
//! the process then starts from the `wrangler.json`, as before.
//!
//! In that format the folders of the stores are fixed, in [`STATE`] next to the
//! file, and workerd does not create them: they come back with the message.
//!
//! The values of the secrets are not in that message: workerd gets them only when
//! the app starts.

/// The header for the process. The app never sees it, and the one of a visitor
/// is removed.
pub(super) const SCHEME_HEADER: &str = "x-edger-scheme";

/// Where workerd keeps what an app stores, when nothing else is said.
pub(super) const STATE: &str = ".cloudflare/state/workerd/v1";

const WORD: usize = 8;
/// `Config.services` and the kind of each one, with its folder first when it has
/// one; then `Config.sockets`, `Socket.http` and `HttpOptions.forwardedProtoHeader`, by
/// their place among the pointers of each one.
const SERVICES: usize = 0;
const KIND: usize = 1;
const FOLDER: usize = 0;
const SOCKETS: usize = 1;
const HTTP: usize = 2;
const FORWARDED_PROTO_HEADER: usize = 0;

/// A configuration in the format of workerd.
pub(super) struct Compiled {
    pub(super) message: Vec<u8>,
    /// Relative to [`STATE`].
    pub(super) folders: Vec<String>,
}

/// `config` with the name of [`SCHEME_HEADER`] in its only socket.
pub(super) fn name_scheme_header(config: &[u8]) -> Option<Compiled> {
    let message = Message::read(config)?;
    let root = message.structure(Place::default())?;
    let Pointer::Structures { first, many: 1 } = message.follow(root.pointer(SOCKETS)?)? else {
        return None;
    };
    let options = message.structure(first.pointer(HTTP)?)?;
    let field = options.pointer(FORWARDED_PROTO_HEADER)?;
    if message.word(field)? != 0 {
        return None;
    }

    let Pointer::Structures { first, many } = message.follow(root.pointer(SERVICES)?)? else {
        return None;
    };
    // The number comes from the message: each one has at least a word of it.
    if many > config.len() / WORD {
        return None;
    }
    let folders = (0..many).filter_map(|service| message.folder(&first.next(service)?));
    let folders = folders.collect();

    // The text goes into a segment of its own, and the field points there.
    let mut segments: Vec<Vec<u8>> = message.segments.iter().map(|old| old.to_vec()).collect();
    let text = format!("{SCHEME_HEADER}\0");
    let far = 0b10 | (segments.len() as u64) << 32;
    let at = field.word * WORD;
    segments[field.segment][at..at + WORD].copy_from_slice(&far.to_le_bytes());
    // A list of bytes, right after this word.
    let list = 0b01 | (0b010 | (text.len() as u64) << 3) << 32;
    let mut segment = list.to_le_bytes().to_vec();
    segment.extend(text.as_bytes());
    segment.resize(segment.len().next_multiple_of(WORD), 0);
    segments.push(segment);

    let mut written = (segments.len() as u32 - 1).to_le_bytes().to_vec();
    for segment in &segments {
        written.extend(((segment.len() / WORD) as u32).to_le_bytes());
    }
    written.resize(written.len().next_multiple_of(WORD), 0);
    written.extend(segments.concat());
    Some(Compiled {
        message: written,
        folders,
    })
}

#[derive(Clone, Copy, Default)]
struct Place {
    segment: usize,
    word: usize,
}

struct Structure {
    at: Place,
    data: usize,
    pointers: usize,
}

impl Structure {
    /// The one that is `many` after this one in a list.
    fn next(&self, many: usize) -> Option<Self> {
        let size = self.data + self.pointers;
        Some(Self {
            at: Place {
                word: self.at.word.checked_add(size.checked_mul(many)?)?,
                ..self.at
            },
            ..*self
        })
    }

    fn pointer(&self, which: usize) -> Option<Place> {
        (which < self.pointers).then(|| Place {
            word: self.at.word + self.data + which,
            ..self.at
        })
    }
}

enum Pointer {
    Structure(Structure),
    Structures {
        first: Structure,
        many: usize,
    },
    /// With its final zero.
    Text {
        at: Place,
        length: usize,
    },
}

struct Message<'a> {
    segments: Vec<&'a [u8]>,
}

impl<'a> Message<'a> {
    fn read(bytes: &'a [u8]) -> Option<Self> {
        let number = |at: usize| {
            let bytes = bytes.get(at..at + 4)?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
        };
        let many = number(0)?.checked_add(1).filter(|many| *many <= 512)?;
        let mut rest = bytes.get((4 + 4 * many).next_multiple_of(WORD)..)?;
        let mut segments = Vec::new();
        for segment in 0..many {
            let size = number(4 + 4 * segment)?.checked_mul(WORD)?;
            segments.push(rest.get(..size)?);
            rest = &rest[size..];
        }
        rest.is_empty().then_some(Self { segments })
    }

    fn word(&self, at: Place) -> Option<u64> {
        let start = at.word.checked_mul(WORD)?;
        let bytes = self.segments.get(at.segment)?.get(start..start + WORD)?;
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    }

    fn structure(&self, at: Place) -> Option<Structure> {
        match self.follow(at)? {
            Pointer::Structure(structure) => Some(structure),
            Pointer::Structures { .. } | Pointer::Text { .. } => None,
        }
    }

    /// The folder below [`STATE`] that a service uses.
    fn folder(&self, service: &Structure) -> Option<String> {
        let kind = self.structure(service.pointer(KIND)?)?;
        let Pointer::Text { at, length } = self.follow(kind.pointer(FOLDER)?)? else {
            return None;
        };
        let start = at.word.checked_mul(WORD)?;
        let text = self.segments.get(at.segment)?.get(start..)?;
        let text = std::str::from_utf8(text.get(..length.checked_sub(1)?)?).ok()?;
        let (_, folder) = text.split_once(&format!("/{STATE}/"))?;
        Some(folder.to_owned())
    }

    fn follow(&self, at: Place) -> Option<Pointer> {
        let (mut at, mut pointer) = (at, self.word(at)?);
        // One in another segment: this word says where the real one is.
        if pointer & 0b11 == 0b10 {
            if pointer & 0b100 != 0 {
                return None;
            }
            at = Place {
                segment: (pointer >> 32) as usize,
                word: (pointer as u32 >> 3) as usize,
            };
            pointer = self.word(at)?;
        }
        let offset = (pointer as u32 as i32 >> 2) as isize;
        let start = Place {
            word: (at.word + 1).checked_add_signed(offset)?,
            ..at
        };
        let sizes = |word: u64| ((word >> 32 & 0xffff) as usize, (word >> 48) as usize);
        match (pointer & 0b11, pointer >> 32 & 0b111) {
            (0b00, _) if pointer != 0 => {
                let (data, pointers) = sizes(pointer);
                Some(Pointer::Structure(Structure {
                    at: start,
                    data,
                    pointers,
                }))
            }
            (0b01, 0b010) => Some(Pointer::Text {
                at: start,
                length: (pointer >> 35) as usize,
            }),
            // Of structures: the first word says how many there are, and their size.
            (0b01, 0b111) => {
                let tag = self.word(start)?;
                let (data, pointers) = sizes(tag);
                let first = Structure {
                    at: Place {
                        word: start.word + 1,
                        ..start
                    },
                    data,
                    pointers,
                };
                let many = (tag as u32 >> 2) as usize;
                Some(Pointer::Structures { first, many })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The message of one service with a folder and of one socket, which says
    /// that it has `many` services.
    fn message(many: u64) -> Vec<u8> {
        let structure =
            |offset: u64, data: u64, pointers: u64| offset << 2 | data << 32 | pointers << 48;
        let list = |offset: u64, kind: u64, size: u64| 1 | offset << 2 | (kind | size << 3) << 32;
        let text = format!("/x/{STATE}/kv/blobs\0");
        let mut words = vec![
            structure(0, 0, 2), // 0: the root, a `Config`.
            list(1, 7, 3),      // 1: `services`, at 3.
            list(4, 7, 3),      // 2: `sockets`, at 7.
            structure(many, 1, 2),
            0,
            0,
            structure(4, 0, 1), // 6: the kind of the service, at 11.
            structure(1, 0, 3), // 7: one socket.
            0,
            0,
            structure(1, 0, 1), // 10: its `http`, at 12.
            list(1, 2, text.len() as u64),
            0, // 12: `forwardedProtoHeader`.
        ];
        let mut text = text.into_bytes();
        text.resize(text.len().next_multiple_of(WORD), 0);
        let bytes = text.chunks(WORD);
        words.extend(bytes.map(|word| u64::from_le_bytes(word.try_into().unwrap())));
        let header = (words.len() as u64) << 32;
        std::iter::once(header)
            .chain(words)
            .flat_map(u64::to_le_bytes)
            .collect()
    }

    #[test]
    fn the_header_is_named_and_the_folders_come_back() {
        let compiled = name_scheme_header(&message(1)).unwrap();
        assert_eq!(compiled.folders, ["kv/blobs"]);
        let named = format!("{SCHEME_HEADER}\0");
        let named = named.as_bytes();
        assert!(compiled.message.windows(named.len()).any(|at| at == named));
        // It is already there.
        assert!(name_scheme_header(&compiled.message).is_none());
    }

    /// The number of services is not a reason to work for long.
    #[test]
    fn a_number_that_the_message_cannot_have_is_refused() {
        for many in [1 << 10, 1 << 29] {
            assert!(name_scheme_header(&message(many)).is_none(), "{many}");
        }
    }

    /// What is not a configuration is refused, and never read past its end.
    #[test]
    fn anything_else_gives_none() {
        for bytes in [&b""[..], b"{}", &[0; 8], &[0xff; 64], &[0; 64]] {
            assert!(name_scheme_header(bytes).is_none(), "{bytes:?}");
        }
        // A message of one segment whose root points everywhere in turn.
        for low in 0..=255u8 {
            let mut bytes = vec![0, 0, 0, 0, 4, 0, 0, 0];
            bytes.extend([low, 0, 0, 0, 1, 0, 9, 0]);
            bytes.extend([low; 24]);
            let _ = name_scheme_header(&bytes);
        }
    }
}
