use anyhow::{Context, Result, bail, ensure};
use idevice::cryptexd::Cryptex1Assets;
use plist::{Dictionary, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Write},
    path::Path,
};

const DEFAULT: &str = "6e71df91b974283dfc481597be19918578dfdd567a26c8f98276cb4dd91e3ab1";
const MAX: usize = 512 * 1024 * 1024;
type Files = HashMap<String, Vec<u8>>;
fn span(bytes: &[u8], start: usize, n: usize) -> Result<&[u8]> {
    bytes
        .get(
            start
                ..start
                    .checked_add(n)
                    .context(xlocale::tr!("Dimensione eccessiva"))?,
        )
        .context(xlocale::tr!("Intervallo DDI non valido"))
}
fn word(b: &[u8], p: usize) -> Result<usize> {
    Ok(u16::from_be_bytes(span(b, p, 2)?.try_into()?) as usize)
}
fn long(b: &[u8], p: usize) -> Result<usize> {
    Ok(u32::from_be_bytes(span(b, p, 4)?.try_into()?) as usize)
}
fn wide(b: &[u8], p: usize) -> Result<usize> {
    Ok(u64::from_be_bytes(span(b, p, 8)?.try_into()?).try_into()?)
}
fn offset(n: usize, size: usize) -> Result<usize> {
    n.checked_mul(size)
        .context(xlocale::tr!("Offset DDI eccessivo"))
}

fn restore(raw: &[u8]) -> Result<Files> {
    let footer = raw
        .get(
            raw.len()
                .checked_sub(512)
                .context(xlocale::tr!("DMG troncato"))?..,
        )
        .context(xlocale::tr!("Footer DMG assente"))?;
    let table: Value = plist::from_bytes(span(raw, wide(footer, 216)?, wide(footer, 224)?)?)?;
    let [entry] = table
        .as_dictionary()
        .and_then(|v| v.get("resource-fork"))
        .and_then(Value::as_dictionary)
        .and_then(|v| v.get("blkx"))
        .and_then(Value::as_array)
        .context(xlocale::tr!("Indice UDIF assente"))?
        .as_slice()
    else {
        bail!(xlocale::tr!("Indice UDIF ambiguo"))
    };
    let runs = entry
        .as_dictionary()
        .and_then(|v| v.get("Data"))
        .and_then(Value::as_data)
        .context(xlocale::tr!("Tabella UDIF assente"))?;
    let capacity = offset(wide(runs, 16)?, 512)?;
    ensure!(
        (1..=2 * MAX).contains(&capacity) && runs.len() >= 204 && (runs.len() - 204) % 40 == 0,
        xlocale::tr!("Dimensione UDIF non valida")
    );
    let mut disk = vec![0; capacity];
    for run in runs[204..].as_chunks::<40>().0 {
        let kind = long(run, 0)?;
        if matches!(kind, 0 | 2 | 0xffffffff) {
            continue;
        }
        let start = offset(wide(run, 8)?, 512)?;
        let size = offset(wide(run, 16)?, 512)?;
        let dest = disk
            .get_mut(start..)
            .and_then(|d| d.get_mut(..size))
            .context(xlocale::tr!("Intervallo UDIF non valido"))?;
        let block = span(raw, wide(run, 24)?, wide(run, 32)?)?;
        match kind {
            1 => {
                ensure!(size == block.len(), xlocale::tr!("Blocco incompleto"));
                dest.copy_from_slice(block)
            }
            0x80000005 => {
                let mut decoder = flate2::read::ZlibDecoder::new(block);
                decoder.read_exact(dest)?;
                ensure!(
                    decoder.read(&mut [0])? == 0,
                    xlocale::tr!("Blocco UDIF troppo lungo")
                )
            }
            _ => bail!(xlocale::tr!("Compressione UDIF sconosciuta")),
        }
    }
    catalog(&disk)
}
fn catalog(disk: &[u8]) -> Result<Files> {
    let size = long(disk, 1064)?;
    ensure!(
        size >= 512 && size.is_power_of_two(),
        xlocale::tr!("Blocco HFS+ non valido")
    );
    let tree = disk
        .get(offset(long(disk, 1312)?, size)?..)
        .context(xlocale::tr!("Catalogo HFS+ assente"))?;
    let node_size = word(tree, 32)?;
    ensure!(node_size >= 512, xlocale::tr!("Nodo HFS+ non valido"));
    let mut leaf = long(tree, 24)?;
    let mut seen = HashSet::new();
    let mut dirs = HashMap::from([(2, String::new())]);
    let mut files = Files::new();
    let mut budget = disk.len();
    while leaf != 0 {
        ensure!(seen.insert(leaf), xlocale::tr!("Ciclo nel catalogo HFS+"));
        let node = span(tree, offset(leaf, node_size)?, node_size)?;
        let count = word(node, 10)?;
        ensure!(
            count <= node_size / 2,
            xlocale::tr!("Catalogo HFS+ non valido")
        );
        for i in 1..=count {
            let record = node
                .get(word(node, node_size - 2 * i)?..)
                .context(xlocale::tr!("Record HFS+ non valido"))?;
            let Some(parent) = dirs.get(&long(record, 2)?) else {
                continue;
            };
            let data = record
                .get(2 + word(record, 0)?..)
                .context(xlocale::tr!("Chiave HFS+ non valida"))?;
            let kind = word(data, 0)?;
            if !matches!(kind, 1 | 2) {
                continue;
            }
            let name = String::from_utf16(
                &span(record, 8, 2 * word(record, 6)?)?
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| u16::from_be_bytes([p[0], p[1]]))
                    .collect::<Vec<_>>(),
            )?;
            if parent.is_empty() && name != "Restore" {
                continue;
            }
            ensure!(
                !matches!(name.as_str(), "" | "." | "..") && !name.contains(['/', '\\', '\0']),
                xlocale::tr!("Percorso HFS+ non valido")
            );
            let path = format!("{parent}/{name}");
            ensure!(path.len() <= 4096, xlocale::tr!("Percorso troppo lungo"));
            if kind == 1 {
                dirs.insert(long(data, 8)?, path);
                continue;
            }
            let Some(key) = path.strip_prefix("/Restore/") else {
                continue;
            };
            let length = wide(data, 88)?;
            budget = budget
                .checked_sub(length)
                .context(xlocale::tr!("Dimensione HFS+ eccessiva"))?;
            let mut content = Vec::with_capacity(length);
            for extent in span(data, 104, 64)?.as_chunks::<8>().0 {
                if content.len() == length {
                    break;
                }
                let n = offset(long(extent, 4)?, size)?.min(length - content.len());
                content.extend_from_slice(span(disk, offset(long(extent, 0)?, size)?, n)?);
            }
            ensure!(
                content.len() == length && files.insert(key.into(), content).is_none(),
                xlocale::tr!("File HFS+ incompleto o duplicato")
            );
        }
        leaf = long(node, 0)?;
    }
    Ok(files)
}
pub(super) fn read(path: &Path, digest: Option<&str>) -> Result<(Dictionary, Files)> {
    let mut raw = Vec::new();
    File::open(path)?
        .take(MAX as u64 + 1)
        .read_to_end(&mut raw)?;
    ensure!(
        raw.len() <= MAX && hex::encode(Sha256::digest(&raw)) == digest.unwrap_or(DEFAULT),
        xlocale::tr!("Immagine diversa dall’archivio verificato. Ripeti l’estrazione.")
    );
    let files = restore(&raw)?;
    let manifest: Dictionary = plist::from_bytes(
        files
            .get("BuildManifest.plist")
            .context(xlocale::tr!("Manifesto assente"))?,
    )?;
    if digest.is_none() {
        ensure!(
            manifest
                .get("ProductBuildVersion")
                .and_then(Value::as_string)
                == Some("27C47"),
            xlocale::tr!("Build DDI inattesa")
        )
    }
    Ok((manifest, files))
}
fn identities(m: &Dictionary) -> Result<impl Iterator<Item = &Dictionary>> {
    Ok(m.get("BuildIdentities")
        .and_then(Value::as_array)
        .context(xlocale::tr!("Identità assenti"))?
        .iter()
        .filter_map(Value::as_dictionary))
}
fn path<'a>(id: &'a Dictionary, key: &str) -> Option<&'a str> {
    id.get("Manifest")?
        .as_dictionary()?
        .get(key)?
        .as_dictionary()?
        .get("Info")?
        .as_dictionary()?
        .get("Path")?
        .as_string()
}
pub(super) fn personalized(m: &Dictionary, files: Files, out: &Path) -> Result<String> {
    let mut paths = identities(m)?.filter_map(|id| {
        Some((
            path(id, "PersonalizedDMG")?,
            path(id, "LoadableTrustCache")?,
        ))
    });
    let invalid_pair = xlocale::tr!("Immagine personalizzata iOS assente o ambigua");
    let (image, cache) = paths.next().context(invalid_pair)?;
    ensure!(paths.all(|pair| pair == (image, cache)), invalid_pair);
    let build = m
        .get("ProductBuildVersion")
        .and_then(Value::as_string)
        .context(xlocale::tr!("Versione DDI assente"))?;
    let parts = [
        ("iOS.dmg", image),
        ("iOS.dmg.trustcache", cache),
        ("BuildManifest.plist", "BuildManifest.plist"),
    ];
    for (dest, src) in parts {
        ensure!(
            files.get(src).is_some_and(|b| !b.is_empty()) && !out.join(dest).try_exists()?,
            xlocale::tr!("Pacchetto iOS incompleto o file già presente")
        )
    }
    for (dest, src) in parts {
        File::create_new(out.join(dest))?.write_all(&files[src])?;
    }
    Ok(build.into())
}
pub(super) fn assets(m: &Dictionary, mut files: Files) -> Result<(String, Cryptex1Assets)> {
    let keys = [
        "Cryptex1,GenericDmg",
        "Cryptex1,GenericTrustCache",
        "Cryptex1,CryptexInfoPlist",
        "Cryptex1,GenericVolume",
    ];
    let mut candidates = identities(m)?.filter(|id| keys.iter().all(|k| path(id, k).is_some()));
    let id = candidates
        .next()
        .context(xlocale::tr!("Manifesto Cryptex assente"))?;
    ensure!(
        candidates.next().is_none(),
        xlocale::tr!("Manifesto Cryptex ambiguo")
    );
    let mut part = |k: &str| {
        files
            .remove(path(id, k).context(xlocale::tr!("Percorso assente"))?)
            .filter(|b| !b.is_empty())
            .context(xlocale::tr!("File Cryptex assente"))
    };
    let data = Cryptex1Assets::from_parts(
        part(keys[0])?,
        part(keys[1])?,
        part(keys[2])?,
        part(keys[3])?,
        id.clone(),
    );
    let info: Dictionary = plist::from_bytes(&data.info)?;
    ensure!(
        info.get("CFBundleIdentifier").and_then(Value::as_string) == Some(super::DDI),
        xlocale::tr!("Identificativo Cryptex errato")
    );
    Ok((
        info.get("CFBundleVersion")
            .and_then(Value::as_string)
            .filter(|s| !s.is_empty())
            .context(xlocale::tr!("Versione Cryptex assente"))?
            .into(),
        data,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cryptex_identity_and_payloads_must_be_unique() {
        let id = plist_macro::plist!({"Manifest":{
            "Cryptex1,GenericDmg":{"Info":{"Path":"image"}},
            "Cryptex1,GenericTrustCache":{"Info":{"Path":"trust"}},
            "Cryptex1,CryptexInfoPlist":{"Info":{"Path":"info"}},
            "Cryptex1,GenericVolume":{"Info":{"Path":"volume"}}
        }});
        let mut m = Dictionary::new();
        m.insert("BuildIdentities".into(), Value::Array(vec![id.clone()]));
        let info =
            plist_macro::plist!({"CFBundleIdentifier":super::super::DDI,"CFBundleVersion":"27.3"});
        let mut data = Vec::new();
        plist::to_writer_binary(&mut data, &info).unwrap();
        let mut files = Files::from([
            ("image".into(), vec![1]),
            ("trust".into(), vec![2]),
            ("info".into(), data),
        ]);
        assert!(assets(&m, files.clone()).is_err());
        files.insert("volume".into(), vec![4]);
        let (version, parts) = assets(&m, files.clone()).unwrap();
        assert_eq!(version, "27.3");
        assert_eq!(parts.volumehash, [4]);
        m.insert("BuildIdentities".into(), Value::Array(vec![id.clone(), id]));
        assert!(assets(&m, files).is_err());
    }
    #[test]
    fn fragmented_restore_in_compressed_udif() {
        let mut disk = vec![0u8; 4096];
        for (pos, value) in [(1064, 512u32), (1312, 3), (1560, 1)] {
            disk[pos..pos + 4].copy_from_slice(&value.to_be_bytes())
        }
        disk[1568..1570].copy_from_slice(&512u16.to_be_bytes());
        let node = &mut disk[2048..2560];
        node[11] = 2;
        for (i, (start, name, parent)) in [(16usize, "Restore", 2u32), (150, "Image", 20)]
            .into_iter()
            .enumerate()
        {
            let p = 510 - 2 * i;
            node[p..p + 2].copy_from_slice(&(start as u16).to_be_bytes());
            let key: Vec<_> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
            let r = &mut node[start..];
            r[1] = (6 + key.len()) as u8;
            r[2..6].copy_from_slice(&parent.to_be_bytes());
            r[7] = name.len() as u8;
            r[8..8 + key.len()].copy_from_slice(&key);
            let data = &mut r[8 + key.len()..];
            data[1] = i as u8 + 1;
            data[11] = 20 + i as u8;
            if i == 1 {
                data[88..96].copy_from_slice(&513u64.to_be_bytes());
                data[107] = 7;
                data[111] = 1;
                data[115] = 5;
                data[119] = 1
            }
        }
        disk[3584..].fill(b'a');
        disk[2560] = b'b';
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
        enc.write_all(&disk).unwrap();
        let mut raw = enc.finish().unwrap();
        let size = raw.len() as u64;
        let mut table = vec![0; 244];
        table[23] = 8;
        table[204] = 128;
        table[207] = 5;
        table[227] = 8;
        table[236..].copy_from_slice(&size.to_be_bytes());
        let index = plist_macro::plist!({"resource-fork":{"blkx":[{"Data":Value::Data(table)}]}});
        plist::to_writer_xml(&mut raw, &index).unwrap();
        let mut footer = [0; 512];
        footer[216..224].copy_from_slice(&size.to_be_bytes());
        footer[224..232].copy_from_slice(&(raw.len() as u64 - size).to_be_bytes());
        raw.extend_from_slice(&footer);
        let files = restore(&raw).unwrap();
        assert_eq!(files["Image"], [vec![b'a'; 512], vec![b'b']].concat());
        disk[2048..2052].copy_from_slice(&1u32.to_be_bytes());
        assert!(catalog(&disk).is_err());
        assert!(restore(&raw[..500]).is_err());
    }
    #[test]
    fn unique_personalized_pair_and_no_overwrite() {
        let pair = |image: &str| plist_macro::plist!({"Manifest":{"PersonalizedDMG":{"Info":{"Path":image}},"LoadableTrustCache":{"Info":{"Path":"Firmware/a.tc"}}}});
        let mut manifest = Dictionary::new();
        manifest.insert("ProductBuildVersion".into(), "17F113".into());
        let files = HashMap::from([
            ("BuildManifest.plist".into(), vec![1]),
            ("a.dmg".into(), vec![2]),
            ("Firmware/a.tc".into(), vec![3]),
        ]);
        let dir = tempfile::tempdir().unwrap();
        for ids in [vec![], vec![pair("a.dmg"), pair("b.dmg")]] {
            manifest.insert("BuildIdentities".into(), Value::Array(ids));
            let err = personalized(&manifest, files.clone(), dir.path()).unwrap_err();
            assert!(err.to_string().contains("assente o ambigua"));
        }
        manifest.insert(
            "BuildIdentities".into(),
            Value::Array(vec![pair("a.dmg"), pair("a.dmg")]),
        );
        assert_eq!(
            personalized(&manifest, files.clone(), dir.path()).unwrap(),
            "17F113"
        );
        assert_eq!(
            std::fs::read(dir.path().join("iOS.dmg.trustcache")).unwrap(),
            [3]
        );
        manifest.insert("BuildIdentities".into(), Value::Array(vec![pair("a.dmg")]));
        assert!(personalized(&manifest, files, dir.path()).is_err());
        assert!(read(&dir.path().join("iOS.dmg"), None).is_err());
    }
}
