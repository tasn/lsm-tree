// Copyright (c) 2024-present, fjall-rs
// This source code is licensed under both the Apache 2.0 and MIT License
// (found in the LICENSE-* files in the repository)

use crate::{checksum::ChecksumType, FormatVersion, TreeType};
use byteorder::ReadBytesExt;
use std::{io::Read, path::Path};

/// Returns a section of the manifest, which must exist
fn section<'a>(toc: &'a sfa::Toc, name: &[u8]) -> crate::Result<&'a sfa::TocEntry> {
    toc.section(name).ok_or_else(|| {
        log::error!(
            "{} section not found in manifest - maybe the file is corrupted?",
            String::from_utf8_lossy(name),
        );
        crate::Error::Unrecoverable
    })
}

pub struct Manifest {
    pub version: FormatVersion,
    pub tree_type: TreeType,
    pub level_count: u8,
}

impl Manifest {
    pub fn decode_from(path: &Path, reader: &sfa::Reader) -> Result<Self, crate::Error> {
        let toc = reader.toc();

        let version = {
            let section = section(toc, b"format_version")?;

            let mut reader = section.buf_reader(path)?;
            let version = reader.read_u8()?;
            FormatVersion::try_from(version).map_err(|()| crate::Error::InvalidVersion(version))?
        };

        let tree_type = {
            let section = section(toc, b"tree_type")?;

            let mut reader = section.buf_reader(path)?;
            let tree_type = reader.read_u8()?;
            tree_type
                .try_into()
                .map_err(|()| crate::Error::InvalidTag(("TreeType", tree_type)))?
        };

        let level_count = {
            let section = section(toc, b"level_count")?;

            let mut reader = section.buf_reader(path)?;
            reader.read_u8()?
        };

        // Currently level count is hard coded to 7
        if level_count != 7 {
            log::error!(
                "Manifest has level count {level_count}, expected 7 - maybe the file is corrupted?"
            );
            return Err(crate::Error::InvalidHeader("Manifest"));
        }

        {
            let filter_hash_type = {
                let section = section(toc, b"filter_hash_type")?;

                section
                    .buf_reader(path)?
                    .bytes()
                    .collect::<Result<Vec<_>, _>>()?
            };

            // Only one supported right now (and probably forever)
            if *filter_hash_type != [u8::from(ChecksumType::Xxh3)] {
                log::error!("Manifest has unsupported filter hash type {filter_hash_type:?} - maybe the file is corrupted?");
                return Err(crate::Error::InvalidHeader("Manifest"));
            }
        }

        Ok(Self {
            version,
            tree_type,
            level_count,
        })
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use test_log::test;

    /// Writes a manifest with the given sections
    fn write_manifest(path: &Path, sections: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut writer = sfa::Writer::from_writer(std::io::BufWriter::new(file));
        for (name, data) in sections {
            writer.start(*name).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }

    fn decode(sections: &[(&str, &[u8])]) -> crate::Result<Manifest> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v0");
        write_manifest(&path, sections);
        let reader = sfa::Reader::new(&path)?;
        Manifest::decode_from(&path, &reader)
    }

    const XXH3: u8 = 0;

    fn valid() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("format_version", vec![FormatVersion::V3.into()]),
            ("tree_type", vec![TreeType::Standard.into()]),
            ("level_count", vec![7]),
            ("filter_hash_type", vec![XXH3]),
        ]
    }

    fn decode_with(sections: &[(&'static str, Vec<u8>)]) -> crate::Result<Manifest> {
        let sections = sections
            .iter()
            .map(|(n, d)| (*n, d.as_slice()))
            .collect::<Vec<_>>();
        decode(&sections)
    }

    #[test]
    fn manifest_decode_valid() {
        let manifest = decode_with(&valid()).unwrap();
        assert_eq!(7, manifest.level_count);
    }

    #[test]
    fn manifest_decode_missing_section_is_error() {
        for idx in 0..valid().len() {
            let mut sections = valid();
            let (name, _) = sections.remove(idx);
            assert!(decode_with(&sections).is_err(), "{name}");
        }
    }

    #[test]
    fn manifest_decode_invalid_values_are_errors() {
        for (idx, value) in [
            (0, vec![255]),
            (1, vec![255]),
            (2, vec![6]),
            (2, vec![255]),
            (3, vec![1]),
            (3, vec![XXH3, XXH3]),
            (3, vec![]),
        ] {
            let mut sections = valid();
            sections[idx].1 = value.clone();
            assert!(
                decode_with(&sections).is_err(),
                "{} = {value:?}",
                sections[idx].0
            );
        }
    }
}
