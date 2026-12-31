//! Reads a SCIP index with the `scip` crate's generated protobuf types.

use crate::symbol::Symbol;
use anyhow::{Context, Result, bail};
use protobuf::Message;
use scip::types::{Index, PositionEncoding};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub symbol: String,
    pub definition: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScipDocument {
    pub path: String,
    pub occurrences: Vec<Occurrence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScipIndex {
    pub documents: Vec<ScipDocument>,
}

pub fn read(path: &Path) -> Result<ScipIndex> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut index = parse(&bytes).with_context(|| format!("decoding {}", path.display()))?;
    drop_targets(&mut index).with_context(|| format!("reading {}", path.display()))?;
    Ok(index)
}

/// The descriptors of a crate's root module, as this tool knows it.
const ROOT: &str = "crate/";

/// Since 1.101 rust-analyzer starts each symbol's descriptors with the Cargo
/// target it is in: `lib/a/f().` for `a/f().`, `bin/app/f().` for `f().`, and
/// `lib/` for `crate/`. This takes the target off again, so that either format
/// gives the same map. Which crate a symbol is in is told by its file.
///
/// The format shows in how the index defines crate roots, and an index which
/// defines things but no root is refused: its symbols would match nothing, and
/// the map would be wrong without saying so.
fn drop_targets(index: &mut ScipIndex) -> Result<()> {
    let mut defined = false;
    let mut targeted = false;
    for occ in index.documents.iter().flat_map(|d| &d.occurrences) {
        let Some(at) = descriptors_at(&occ.symbol).filter(|_| occ.definition) else {
            continue;
        };
        let descriptors = &occ.symbol[at..];
        if descriptors == ROOT {
            return Ok(());
        }
        defined = true;
        targeted |= target_len(descriptors) == Some(descriptors.len());
    }
    if defined && !targeted {
        bail!("no crate root among the definitions; has rust-analyzer's symbol format changed?");
    }
    for doc in &mut index.documents {
        for occ in &mut doc.occurrences {
            drop_target(&mut occ.symbol);
        }
    }
    Ok(())
}

fn drop_target(symbol: &mut String) {
    let Some(at) = descriptors_at(symbol) else {
        return;
    };
    if let Some(len) = target_len(&symbol[at..]) {
        symbol.replace_range(at..at + len, "");
        if symbol.len() == at {
            symbol.push_str(ROOT);
        }
    }
}

/// Where the descriptors of a global symbol start.
fn descriptors_at(symbol: &str) -> Option<usize> {
    let descriptors = Symbol::parse(symbol)?.descriptors;
    Some(symbol.len() - descriptors.len())
}

/// The length of the target that `descriptors` start with. A package has one
/// library and one build script, so only the other kinds are named.
fn target_len(descriptors: &str) -> Option<usize> {
    let (kind, rest) = descriptors.split_once('/')?;
    let name = match kind {
        "lib" | "proc-macro" | "custom-build" => 0,
        "bin" | "example" | "test" | "bench" => match rest.strip_prefix('`') {
            Some(quoted) => quoted.find("`/")? + 3,
            None => rest.find('/')? + 1,
        },
        _ => return None,
    };
    Some(kind.len() + 1 + name)
}

pub fn parse(bytes: &[u8]) -> Result<ScipIndex> {
    let index = Index::parse_from_bytes(bytes).context("not a SCIP index")?;
    let mut documents = Vec::with_capacity(index.documents.len());
    for doc in index.documents {
        match doc.position_encoding.enum_value() {
            Ok(PositionEncoding::UTF8CodeUnitOffsetFromLineStart) => {},
            Ok(other) => bail!(
                "{}: unsupported SCIP position encoding {other:?} (need UTF8CodeUnitOffsetFromLineStart)",
                doc.relative_path
            ),
            Err(n) => bail!("{}: unknown SCIP position encoding {n}", doc.relative_path),
        }
        let mut occurrences = Vec::with_capacity(doc.occurrences.len());
        for occ in &doc.occurrences {
            let r = occ
                .range
                .iter()
                .map(|&n| u32::try_from(n))
                .collect::<Result<Vec<u32>, _>>()
                .with_context(|| {
                    format!("{}: negative range {:?}", doc.relative_path, occ.range)
                })?;
            let (start_line, start_col, end_line, end_col) = match r[..] {
                [l, s, e] => (l, s, l, e),
                [sl, sc, el, ec] => (sl, sc, el, ec),
                _ => bail!("{}: malformed range {:?}", doc.relative_path, occ.range),
            };
            occurrences.push(Occurrence {
                start_line,
                start_col,
                end_line,
                end_col,
                symbol: occ.symbol.clone(),
                definition: occ.symbol_roles & 1 != 0,
            });
        }
        documents.push(ScipDocument {
            path: doc.relative_path,
            occurrences,
        });
    }
    documents.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ScipIndex { documents })
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::{EnumOrUnknown, Message};
    use scip::types::{Document, Index, Occurrence as Occ, PositionEncoding};

    fn occ(range: &[i32], symbol: &str, roles: i32) -> Occ {
        Occ {
            range: range.to_vec(),
            symbol: symbol.into(),
            symbol_roles: roles,
            ..Default::default()
        }
    }

    fn doc(path: &str, enc: PositionEncoding, occs: Vec<Occ>) -> Document {
        Document {
            relative_path: path.into(),
            position_encoding: EnumOrUnknown::new(enc),
            occurrences: occs,
            ..Default::default()
        }
    }

    fn bytes(docs: Vec<Document>) -> Vec<u8> {
        Index {
            documents: docs,
            ..Default::default()
        }
        .write_to_bytes()
        .unwrap()
    }

    const UTF8: PositionEncoding = PositionEncoding::UTF8CodeUnitOffsetFromLineStart;

    #[test]
    fn documents_sorted_and_ranges_decoded() {
        let b = bytes(vec![
            doc("b.rs", UTF8, vec![occ(&[3, 4, 9], "s b", 0)]),
            doc(
                "a.rs",
                UTF8,
                vec![occ(&[1, 2, 5, 6], "s a", 1), occ(&[7, 0, 3], "s c", 8)],
            ),
        ]);
        let idx = parse(&b).unwrap();
        let paths: Vec<_> = idx.documents.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, ["a.rs", "b.rs"]);
        assert_eq!(
            idx.documents[0].occurrences[0],
            Occurrence {
                start_line: 1,
                start_col: 2,
                end_line: 5,
                end_col: 6,
                symbol: "s a".into(),
                definition: true
            }
        );
        // roles = 8 has other bits set but not the definition bit
        assert_eq!(
            idx.documents[0].occurrences[1],
            Occurrence {
                start_line: 7,
                start_col: 0,
                end_line: 7,
                end_col: 3,
                symbol: "s c".into(),
                definition: false
            }
        );
        assert_eq!(idx.documents[1].occurrences[0].end_line, 3);
        assert_eq!(idx.documents[1].occurrences[0].end_col, 9);
    }

    #[test]
    fn definition_is_bit_zero_only() {
        let b = bytes(vec![doc(
            "a.rs",
            UTF8,
            vec![occ(&[0, 0, 1], "s", 3), occ(&[0, 0, 1], "s", 2)],
        )]);
        let o = &parse(&b).unwrap().documents[0].occurrences;
        assert!(o[0].definition);
        assert!(!o[1].definition);
    }

    #[test]
    fn other_encodings_are_rejected_by_name() {
        let b = bytes(vec![doc(
            "a.rs",
            PositionEncoding::UTF16CodeUnitOffsetFromLineStart,
            vec![],
        )]);
        let e = parse(&b).unwrap_err().to_string();
        assert!(e.contains("a.rs") && e.contains("UTF16"), "{e}");
        let b = bytes(vec![doc(
            "a.rs",
            PositionEncoding::UnspecifiedPositionEncoding,
            vec![],
        )]);
        assert!(parse(&b).is_err());
    }

    #[test]
    fn malformed_ranges_are_errors() {
        for r in [&[1, 2][..], &[1, 2, 3, 4, 5], &[-1, 0, 1]] {
            let b = bytes(vec![doc("a.rs", UTF8, vec![occ(r, "s", 0)])]);
            assert!(parse(&b).is_err(), "{r:?}");
        }
    }

    fn index(symbols: &[(&str, bool)]) -> ScipIndex {
        let occs = symbols
            .iter()
            .map(|(s, def)| {
                occ(
                    &[0, 0, 1],
                    &format!("rust-analyzer cargo {s}"),
                    i32::from(*def),
                )
            })
            .collect();
        parse(&bytes(vec![doc("a.rs", UTF8, occs)])).unwrap()
    }

    fn symbols(index: &ScipIndex) -> Vec<&str> {
        index.documents[0]
            .occurrences
            .iter()
            .map(|o| {
                o.symbol
                    .strip_prefix("rust-analyzer cargo ")
                    .unwrap_or(&o.symbol)
            })
            .collect()
    }

    // As rust-analyzer 1.101 writes them, then as 1.100 did.
    #[test]
    fn target_prefixes_are_dropped() {
        let pairs = [
            ("app 0.1.0 lib/", "app 0.1.0 crate/"),
            ("app 0.1.0 lib/a/b/", "app 0.1.0 a/b/"),
            (
                "app 0.1.0 lib/a/impl#[S][`Add<Self>`]add().",
                "app 0.1.0 a/impl#[S][`Add<Self>`]add().",
            ),
            ("mac 0.1.0 proc-macro/command:", "mac 0.1.0 command:"),
            ("app 0.1.0 custom-build/main().", "app 0.1.0 main()."),
            ("app 0.1.0 bin/app/", "app 0.1.0 crate/"),
            ("app 0.1.0 bin/app/run().", "app 0.1.0 run()."),
            ("app 0.1.0 bin/`my-app`/run().", "app 0.1.0 run()."),
            ("app 0.1.0 test/it/it_runs().", "app 0.1.0 it_runs()."),
            ("app 0.1.0 example/demo/bin/", "app 0.1.0 bin/"),
            ("app 0.1.0 bench/speed/lib/x().", "app 0.1.0 lib/x()."),
            (
                "core https://github.com/rust-lang/rust/library/core lib/ops/Add#",
                "core https://github.com/rust-lang/rust/library/core ops/Add#",
            ),
        ];
        let mut new = index(&pairs.map(|(new, _)| (new, true)));
        drop_targets(&mut new).unwrap();
        assert_eq!(symbols(&new), pairs.map(|(_, old)| old));
    }

    // Modules can be called `lib` or `bin`, so the names alone do not tell.
    #[test]
    fn older_indexes_keep_modules_named_like_targets() {
        let old = [
            ("app 0.1.0 crate/", true),
            ("app 0.1.0 lib/", true),
            ("app 0.1.0 lib/run().", false),
            ("app 0.1.0 bin/tool/run().", true),
        ];
        let mut index = index(&old);
        drop_targets(&mut index).unwrap();
        assert_eq!(symbols(&index), old.map(|(s, _)| s));
    }

    #[test]
    fn a_reference_does_not_decide_the_format() {
        let mut index = index(&[("app 0.1.0 lib/", true), ("other 1.0.0 crate/", false)]);
        drop_targets(&mut index).unwrap();
        assert_eq!(symbols(&index), ["app 0.1.0 crate/", "other 1.0.0 crate/"]);
    }

    #[test]
    fn an_index_in_another_format_is_an_error() {
        let mut other = index(&[("app 0.1.0 root/lib/run().", true)]);
        let e = drop_targets(&mut other).unwrap_err().to_string();
        assert!(e.contains("no crate root"), "{e}");
        let mut empty = index(&[]);
        assert!(drop_targets(&mut empty).is_ok());
    }

    #[test]
    fn locals_and_odd_symbols_are_left_alone() {
        let mut index = index(&[("app 0.1.0 lib/", true)]);
        for symbol in [
            "local 3",
            "local enclosed by rust-analyzer cargo a 1 lib/f().",
            "short lib/",
        ] {
            index.documents[0].occurrences[0].symbol = symbol.into();
            let mut o = index.documents[0].occurrences[0].clone();
            drop_target(&mut o.symbol);
            assert_eq!(o.symbol, symbol);
        }
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(parse(&[0xff, 0xff, 0xff]).is_err());
    }
}
