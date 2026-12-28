// A finished isolated build is untrusted input. Check it and write a new archive for `docker load`.
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, hash_map::RandomState},
    fs::File,
    hash::BuildHasher,
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::FileExt},
};
use tar::EntryType;

const MAX_BLOBS: usize = 4096;
const MAX_LAYERS: usize = 127;
// An empty directory takes 512 bytes in a layer and a whole block on the host.
const ENTRY_COST: u64 = 4096;
const MAX_METADATA: u64 = 4 << 20;

// Labels, history and ONBUILD are dropped: host tools act on labels, and a later build runs ONBUILD.
const CONFIG_KEYS: [&str; 11] = [
    "User",
    "Env",
    "Entrypoint",
    "Cmd",
    "WorkingDir",
    "Volumes",
    "ExposedPorts",
    "StopSignal",
    "StopTimeout",
    "Healthcheck",
    "Shell",
];

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Manifest {
    config: String,
    layers: Vec<String>,
}

#[derive(Clone, Copy)]
struct Blob {
    offset: u64,
    size: u64,
}

pub struct Image {
    file: File,
    config: Vec<u8>,
    layers: Vec<(String, Blob)>,
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

struct Section<'a> {
    file: &'a File,
    offset: u64,
    end: u64,
}

impl<'a> Section<'a> {
    fn new(file: &'a File, blob: Blob) -> Self {
        Self {
            file,
            offset: blob.offset,
            end: blob.offset + blob.size,
        }
    }
}

impl Read for Section<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = usize::try_from(self.end - self.offset).unwrap_or(usize::MAX);
        let len = left.min(buf.len());
        let n = self.file.read_at(&mut buf[..len], self.offset)?;
        self.offset += n as u64;
        Ok(n)
    }
}

struct Hashed<R>(R, Sha256);

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.update(&buf[..n]);
        Ok(n)
    }
}

fn index(file: &File, size: u64) -> io::Result<HashMap<String, Blob>> {
    let mut blobs = HashMap::new();
    let mut archive = tar::Archive::new(Section::new(file, Blob { offset: 0, size }));
    for (n, entry) in archive.entries()?.raw(true).enumerate() {
        let entry = entry?;
        if n == MAX_BLOBS {
            return Err(invalid("Too many image archive entries"));
        }
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        let blob = Blob {
            offset: entry.raw_file_position(),
            size: entry.size(),
        };
        let name = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| invalid("Invalid image archive path"))?;
        if !kind.is_file()
            || blob
                .offset
                .checked_add(blob.size)
                .is_none_or(|end| end > size)
            || blobs.insert(name, blob).is_some()
        {
            return Err(invalid("Unexpected image archive entry"));
        }
    }
    Ok(blobs)
}

fn metadata(file: &File, blobs: &HashMap<String, Blob>, name: &str) -> io::Result<Vec<u8>> {
    let blob = *blobs
        .get(name)
        .filter(|b| b.size <= MAX_METADATA)
        .ok_or_else(|| invalid("Missing or oversized image metadata"))?;
    let mut data = Vec::new();
    Section::new(file, blob).read_to_end(&mut data)?;
    Ok(data)
}

// Docker decompresses any layer that starts with a known signature, even if it is also a valid tar.
fn compressed(start: &[u8]) -> bool {
    matches!(
        start,
        [0x1f, 0x8b, ..]
            | [0x28, 0xb5, 0x2f, 0xfd, ..]
            | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..]
            | [0x04, 0x22, 0x4d, 0x18, ..]
            | [b'B', b'Z', b'h', ..]
            | [0xfd, b'7', b'z', b'X', b'Z', ..]
    )
}

// The tar crate splits records at newlines, which binary attribute values can contain.
fn pax_records(mut data: &[u8]) -> io::Result<Vec<(&[u8], &[u8])>> {
    let malformed = || invalid("Malformed image layer metadata");
    let mut records = Vec::new();
    while !data.is_empty() {
        let space = data.iter().position(|b| *b == b' ').ok_or_else(malformed)?;
        let size = std::str::from_utf8(&data[..space])
            .ok()
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|size| *size > space + 1 && *size <= data.len())
            .ok_or_else(malformed)?;
        let (record, rest) = data.split_at(size);
        let field = record[space + 1..]
            .strip_suffix(b"\n")
            .ok_or_else(malformed)?;
        let equals = field
            .iter()
            .position(|b| *b == b'=')
            .ok_or_else(malformed)?;
        records.push((&field[..equals], &field[equals + 1..]));
        data = rest;
    }
    Ok(records)
}

fn until_nul(field: &[u8]) -> &[u8] {
    field.split(|b| *b == 0).next().unwrap_or_default()
}

fn header_path(header: &[u8; 512]) -> io::Result<Vec<u8>> {
    let star = header[508..] == *b"tar\0";
    let prefix = until_nul(&header[345..if star { 476 } else { 500 }]);
    let name = until_nul(&header[..100]);
    let gnu = header[257..265] == *b"ustar  \0";
    // Go reads two times here in a GNU header, or a prefix if they are not valid numbers.
    let times = header[345..369]
        .iter()
        .all(|b| matches!(b, 0 | b'0'..=b'7'));
    if prefix.is_empty() || (gnu && times) || !(gnu || header[257..263] == *b"ustar\0") {
        return Ok(name.to_vec());
    }
    if gnu {
        return Err(invalid("Unsupported image layer entry"));
    }
    Ok([prefix, b"/", name].concat())
}

// Docker creates parent folders that a layer does not list, so count each folder once.
struct Paths {
    // A secret base for the path hashes, so that a layer cannot choose colliding names.
    base: u64,
    folders: HashSet<u64>,
    links: HashSet<u64>,
}

impl Paths {
    fn new() -> Self {
        Self {
            base: RandomState::new().hash_one(0) >> 4,
            folders: HashSet::new(),
            links: HashSet::new(),
        }
    }

    fn count(&mut self, path: &[u8], kind: EntryType) -> io::Result<u64> {
        const PRIME: u64 = (1 << 61) - 1;
        let unsupported = || invalid("Unsupported image layer entry");
        let mut hash = 1;
        let mut prefixes = Vec::new();
        for part in path.split(|b| *b == b'/') {
            match part {
                b"" | b"." => continue,
                b".." => return Err(unsupported()),
                _ => {}
            }
            for byte in part.iter().chain(b"/") {
                let next = u128::from(hash) * u128::from(self.base) + u128::from(*byte);
                // The remainder for 2^61 - 1, up to one multiple.
                hash = (next as u64 & PRIME) + (next >> 61) as u64;
            }
            prefixes.push(hash);
        }
        let Some(entry) = prefixes.pop() else {
            return Ok(1);
        };
        let mut count = 1;
        // The parents of a known folder are known too.
        for folder in prefixes.iter().rev() {
            // A link can lead to folders that no path in the layer names.
            if self.links.contains(folder) {
                return Err(unsupported());
            }
            if !self.folders.insert(*folder) {
                break;
            }
            count += 1;
        }
        match kind {
            EntryType::Directory => {
                self.links.remove(&entry);
                self.folders.insert(entry);
            }
            EntryType::Link | EntryType::Symlink => {
                if self.folders.contains(&entry) {
                    return Err(unsupported());
                }
                self.links.insert(entry);
            }
            _ => {}
        }
        Ok(count)
    }
}

// Docker writes a sparse file's full logical size, and disagreeing parsers could hide one.
// Returns the number of files and folders, up to the limit.
fn scan_layer(layer: &mut impl Read, limit: u64, paths: &mut Paths) -> io::Result<u64> {
    let mut count = 0;
    paths.folders = HashSet::new();
    let (mut long_name, mut pax_path) = (Vec::new(), Vec::new());
    let mut archive = tar::Archive::new(layer);
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let header_only = matches!(
            kind,
            EntryType::Link
                | EntryType::Symlink
                | EntryType::Char
                | EntryType::Block
                | EntryType::Directory
                | EntryType::Fifo
        );
        let extension = kind.is_gnu_longname()
            || kind.is_gnu_longlink()
            || kind.is_pax_local_extensions()
            || kind.is_pax_global_extensions();
        // Go reads an old-style NUL type with a trailing slash as a directory without data.
        let known = match entry.header().as_bytes()[156] {
            0 => entry.size() == 0,
            flag => matches!(flag, b'0'..=b'7' | b'x' | b'g' | b'L' | b'K'),
        };
        if !known
            || (count == 0 && compressed(entry.header().as_bytes()))
            || (header_only && entry.size() != 0)
            || (extension && entry.size() > 1 << 20)
        {
            return Err(invalid("Unsupported image layer entry"));
        }
        let mut data = Vec::new();
        if extension {
            entry.read_to_end(&mut data)?;
        }
        if kind.is_pax_local_extensions() || kind.is_pax_global_extensions() {
            let records = pax_records(&data)?;
            if records
                .iter()
                .any(|(key, _)| *key == b"size" || key.starts_with(b"GNU.sparse"))
            {
                return Err(invalid("Unsupported image layer entry"));
            }
            // Go returns a global header as a file with its own name and drops any pending name.
            if kind.is_pax_global_extensions() {
                long_name.clear();
            }
            pax_path = records
                .iter()
                .rfind(|(key, _)| *key == b"path")
                .map_or(Vec::new(), |(_, value)| value.to_vec());
        } else if kind.is_gnu_longname() {
            long_name = until_nul(&data).to_vec();
        }
        if extension && !kind.is_pax_global_extensions() {
            count += 1;
        } else {
            let names = [
                std::mem::take(&mut long_name),
                std::mem::take(&mut pax_path),
            ];
            let path = match names.into_iter().find(|name| !name.is_empty()) {
                Some(name) => name,
                None => header_path(entry.header().as_bytes())?,
            };
            count += paths.count(&path, kind)?;
        }
        if count > limit {
            return Err(invalid("Image exceeds the build memory limit"));
        }
    }
    Ok(count)
}

fn clean_config(data: &[u8], template: &str) -> io::Result<(Vec<u8>, Vec<String>)> {
    let source: Value = serde_json::from_slice(data)?;
    let digests: Vec<String> = serde_json::from_value(source["rootfs"]["diff_ids"].clone())?;
    let digests = digests
        .iter()
        .map(|id| {
            id.strip_prefix("sha256:")
                .filter(|hex| {
                    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
                .map(str::to_owned)
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid("Invalid image layer digest"))?;
    if source["os"] != "linux" || !source["architecture"].is_string() {
        return Err(invalid("Expected a Linux image"));
    }
    let mut config: Map<String, Value> = CONFIG_KEYS
        .iter()
        .filter_map(|key| {
            let value = source["config"].get(key).filter(|v| !v.is_null())?;
            Some((key.to_string(), value.clone()))
        })
        .collect();
    config.insert("Labels".into(), json!({"sandport.template":template}));
    let mut clean = json!({
        "architecture":source["architecture"], "os":"linux", "config":config,
        "rootfs":{"type":"layers","diff_ids":source["rootfs"]["diff_ids"]}
    });
    for key in ["variant", "created"] {
        if source[key].is_string() {
            clean[key] = source[key].clone();
        }
    }
    Ok((serde_json::to_vec(&clean)?, digests))
}

impl Image {
    pub fn read(file: File, template: &str, limit: u64) -> io::Result<Self> {
        let size = file.metadata()?.len();
        let blobs = index(&file, size)?;
        let manifests: Vec<Manifest> =
            serde_json::from_slice(&metadata(&file, &blobs, "manifest.json")?)?;
        let [manifest] = manifests.as_slice() else {
            return Err(invalid("Expected one image"));
        };
        let (config, digests) =
            clean_config(&metadata(&file, &blobs, &manifest.config)?, template)?;
        if digests.len() != manifest.layers.len() || digests.len() > MAX_LAYERS {
            return Err(invalid("Invalid image layers"));
        }
        let mut total = 0u64;
        let mut layers = Vec::new();
        let mut paths = Paths::new();
        for (digest, path) in digests.into_iter().zip(&manifest.layers) {
            let blob = *blobs
                .get(path)
                .ok_or_else(|| invalid("Missing image layer"))?;
            total = total.saturating_add(blob.size);
            let left = limit
                .checked_sub(total)
                .ok_or_else(|| invalid("Image exceeds the build memory limit"))?;
            let mut layer = Hashed(Section::new(&file, blob), Sha256::new());
            total += scan_layer(&mut layer, left / ENTRY_COST, &mut paths)? * ENTRY_COST;
            io::copy(&mut layer, &mut io::sink())?;
            if hex::encode(layer.1.finalize()) != digest {
                return Err(invalid("Image layer digest mismatch"));
            }
            layers.push((digest, blob));
        }
        Ok(Self {
            file,
            config,
            layers,
        })
    }

    pub fn write(&self, tag: &str, out: impl Write) -> io::Result<()> {
        let mut archive = tar::Builder::new(out);
        let mut append = |name: &str, size: u64, data: &mut dyn Read| {
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(size);
            archive.append_data(&mut header, name, data)
        };
        let config = format!("{}.json", hex::encode(Sha256::digest(&self.config)));
        append(
            &config,
            self.config.len() as u64,
            &mut self.config.as_slice(),
        )?;
        let mut names = Vec::new();
        let mut written = HashSet::new();
        for (digest, blob) in &self.layers {
            let name = format!("{digest}/layer.tar");
            if written.insert(digest) {
                append(&name, blob.size, &mut Section::new(&self.file, *blob))?;
            }
            names.push(name);
        }
        let manifest =
            serde_json::to_vec(&json!([{"Config":config,"RepoTags":[tag],"Layers":names}]))?;
        append(
            "manifest.json",
            manifest.len() as u64,
            &mut manifest.as_slice(),
        )?;
        archive.into_inner()?.flush()
    }
}

// Runs inside the builder guest with the same parser that validated the context on the host.
pub fn unpack_context(archive: &std::path::Path, target: &std::path::Path) -> io::Result<()> {
    let data = flate2::read::MultiGzDecoder::new(File::open(archive)?);
    let mut archive = tar::Archive::new(data);
    archive.set_preserve_permissions(true);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.unpack_in(target)? {
            let path = entry.path_bytes();
            return Err(invalid(&format!(
                "Unsafe build context path {:?}",
                std::ffi::OsStr::from_bytes(&path)
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: u64 = 1 << 20;

    fn layer(kind: EntryType, size: u64, pax: Option<(&str, &str)>) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        if let Some((key, value)) = pax {
            tar.append_pax_extensions([(key, value.as_bytes())])
                .unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_path("file").unwrap();
        header.set_cksum();
        tar.append(&header, vec![b'x'; size as usize].as_slice())
            .unwrap();
        tar.into_inner().unwrap()
    }

    fn sha(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    fn save(files: &[(&str, &[u8])]) -> File {
        let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
        for (name, data) in files {
            let mut header = tar::Header::new_ustar();
            header.set_size(data.len() as u64);
            tar.append_data(&mut header, name, *data).unwrap();
        }
        tar.into_inner().unwrap()
    }

    fn image(data: &[u8], digest: &str) -> File {
        let config = json!({"architecture":"amd64","os":"linux","author":"attacker",
            "history":[{"created_by":"secret"}],
            "config":{"Env":["A=B"],"User":"1000","OnBuild":["RUN evil"],
                "Labels":{"sandport.id":"sbx_other","traefik.enable":"true"}},
            "rootfs":{"type":"layers","diff_ids":[format!("sha256:{digest}")]}});
        let manifest =
            json!([{"Config":"config","RepoTags":["sandport-template:other"],"Layers":["layer"]}]);
        save(&[
            ("layer", data),
            ("config", config.to_string().as_bytes()),
            ("manifest.json", manifest.to_string().as_bytes()),
        ])
    }

    #[test]
    fn rewrites_tags_labels_and_build_triggers() {
        let data = layer(EntryType::Regular, 5, None);
        let digest = sha(&data);
        let image = Image::read(image(&data, &digest), "tpl_mine", LIMIT).unwrap();
        let mut out = Vec::new();
        image.write("sandport-template:mine", &mut out).unwrap();
        let mut files = HashMap::new();
        for entry in tar::Archive::new(out.as_slice()).entries().unwrap() {
            let mut entry = entry.unwrap();
            let mut body = Vec::new();
            entry.read_to_end(&mut body).unwrap();
            files.insert(entry.path().unwrap().to_str().unwrap().to_owned(), body);
        }
        assert_eq!(files.len(), 3);
        let manifest: Value = serde_json::from_slice(&files["manifest.json"]).unwrap();
        assert_eq!(manifest[0]["RepoTags"], json!(["sandport-template:mine"]));
        assert_eq!(files[manifest[0]["Layers"][0].as_str().unwrap()], data);
        let config: Value =
            serde_json::from_slice(&files[manifest[0]["Config"].as_str().unwrap()]).unwrap();
        assert_eq!(
            config["config"],
            json!({"Env":["A=B"],"User":"1000","Labels":{"sandport.template":"tpl_mine"}})
        );
        assert!(config.get("history").is_none() && config.get("author").is_none());
    }

    #[test]
    fn refuses_changed_oversized_or_expanding_layers() {
        let read =
            |data: &[u8], limit| Image::read(image(data, &sha(data)), "tpl_mine", limit).map(drop);
        let good = layer(EntryType::Regular, 5, None);
        let cost = good.len() as u64 + ENTRY_COST;
        assert!(read(&good, cost).is_ok());
        assert!(read(&good, cost - 1).is_err());
        assert!(Image::read(image(&good, &"0".repeat(64)), "tpl_mine", LIMIT).is_err());
        for (kind, size, pax) in [
            (EntryType::GNUSparse, 5, None),
            (EntryType::Symlink, 5, None),
            (EntryType::Regular, 5, Some(("size", "1"))),
            (
                EntryType::Regular,
                5,
                Some(("GNU.sparse.realsize", "1000000000000")),
            ),
        ] {
            let data = layer(kind, size, pax);
            assert!(read(&data, LIMIT).is_err(), "{kind:?} {pax:?}");
        }
    }

    #[test]
    fn charges_for_folders_that_a_layer_leaves_out() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(0);
        tar.append_data(&mut header, "d/".repeat(49) + "f", io::empty())
            .unwrap();
        let data = tar.into_inner().unwrap();
        let cost = data.len() as u64 + 50 * ENTRY_COST;
        let read = |limit| Image::read(image(&data, &sha(&data)), "tpl_mine", limit);
        assert!(read(cost - 1).is_err());
        assert!(read(cost).is_ok());
    }

    const USTAR: &[u8] = b"ustar\x0000";

    // Counts raw headers, as a hostile layer would have. The prefix goes in its own field.
    fn count(entries: &[(EntryType, &str, &str)], magic: &[u8]) -> io::Result<u64> {
        count_next(entries, magic, &mut Paths::new())
    }

    fn count_next(
        entries: &[(EntryType, &str, &str)],
        magic: &[u8],
        paths: &mut Paths,
    ) -> io::Result<u64> {
        let mut tar = tar::Builder::new(Vec::new());
        for (kind, prefix, name) in entries {
            let mut header = tar::Header::new_ustar();
            let body = match kind {
                EntryType::XHeader => format!("{} path={name}\n", name.len() + 9),
                EntryType::GNULongName => format!("{name}\0"),
                _ => {
                    header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
                    String::new()
                }
            };
            header.as_mut_bytes()[257..][..magic.len()].copy_from_slice(magic);
            header.as_mut_bytes()[345..][..prefix.len()].copy_from_slice(prefix.as_bytes());
            header.set_entry_type(*kind);
            header.set_size(body.len() as u64);
            header.set_cksum();
            tar.append(&header, body.as_bytes()).unwrap();
        }
        scan_layer(&mut tar.into_inner().unwrap().as_slice(), LIMIT, paths)
    }

    #[test]
    fn counts_every_folder_a_layer_can_create() {
        use EntryType::{Directory, GNULongName, Regular, XHeader};
        let listed = [
            (Directory, "", "./"),
            (Directory, "", "./a/"),
            (Directory, "", "a/b"),
            (Regular, "", "a/b/c"),
            (Regular, "", "/a/b/d"),
        ];
        assert_eq!(count(&listed, USTAR).unwrap(), 5);
        // Go reads the prefix without checking the version.
        for magic in [USTAR, b"ustar\x0099"] {
            assert_eq!(count(&[(Regular, "a/b", "c")], magic).unwrap(), 3);
        }
        let pax = [(XHeader, "", "a/b/c"), (Regular, "", "f")];
        assert_eq!(count(&pax, USTAR).unwrap(), 4);
        let long = [
            (GNULongName, "", "a/b/c"),
            (XHeader, "", "x"),
            (Regular, "", "f"),
        ];
        assert_eq!(count(&long, USTAR).unwrap(), 5);
    }

    #[test]
    fn counts_folders_named_by_a_global_header() {
        use EntryType::{Regular, XGlobalHeader, XHeader};
        assert_eq!(count(&[(XGlobalHeader, "a/b", "c")], USTAR).unwrap(), 3);
        // Go applies pending names to the global header at most, never to the file after it.
        let pending = [
            (XHeader, "", "xxxx"),
            (XGlobalHeader, "", "g"),
            (Regular, "", "a/b/c"),
        ];
        assert_eq!(count(&pending, USTAR).unwrap(), 5);
        let mut tar = tar::Builder::new(Vec::new());
        let body = b"14 path=a/b/c\n";
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(XGlobalHeader);
        header.set_path("g").unwrap();
        header.set_size(body.len() as u64);
        header.set_cksum();
        tar.append(&header, body.as_slice()).unwrap();
        let data = tar.into_inner().unwrap();
        assert_eq!(
            scan_layer(&mut data.as_slice(), LIMIT, &mut Paths::new()).unwrap(),
            3
        );
    }

    #[test]
    fn refuses_paths_that_can_lead_to_other_folders() {
        use EntryType::{Directory, Link, Regular, Symlink};
        // containerd follows the link and creates its whole target, again after each new link.
        for link in [Symlink, Link] {
            assert!(count(&[(link, "", "s"), (Regular, "", "s/f")], USTAR).is_err());
            let relinked = [
                (Directory, "", "a/b"),
                (link, "", "a"),
                (Regular, "", "a/b/c"),
            ];
            assert!(count(&relinked, USTAR).is_err());
        }
        assert!(count(&[(Regular, "", "a/../b")], USTAR).is_err());
        // Go falls back to the prefix in a GNU header without valid times.
        assert!(count(&[(Regular, "a/b", "c")], b"ustar  \0").is_err());
        let times = [(Regular, "14371337000", "c")];
        assert_eq!(count(&times, b"ustar  \0").unwrap(), 1);
        // A listed folder replaces the link.
        let replaced = [
            (Symlink, "", "a"),
            (Directory, "", "a"),
            (Regular, "", "a/f"),
        ];
        assert_eq!(count(&replaced, USTAR).unwrap(), 3);
        // Some storage drivers show a layer the links below it, but never reuse its own folders.
        let mut paths = Paths::new();
        let first = [(Symlink, "", "s"), (Regular, "", "a/b/c")];
        assert_eq!(count_next(&first, USTAR, &mut paths).unwrap(), 4);
        let second = [(Regular, "", "a/b/c")];
        assert_eq!(count_next(&second, USTAR, &mut paths).unwrap(), 3);
        assert!(count_next(&[(Regular, "", "s/f")], USTAR, &mut paths).is_err());
    }

    #[test]
    fn counts_an_unlisted_folder_once() {
        let names: Vec<_> = (0..200).map(|n| format!("a/b/c/d/e/f/{n}")).collect();
        let files: Vec<_> = names
            .iter()
            .map(|name| (EntryType::Regular, "", name.as_str()))
            .collect();
        assert_eq!(count(&files, USTAR).unwrap(), 206);
    }

    #[test]
    fn refuses_layers_that_docker_would_decompress() {
        let named = |start: &[u8]| {
            let mut header = tar::Header::new_ustar();
            header.set_size(0);
            header.as_mut_bytes()[..start.len()].copy_from_slice(start);
            header.set_cksum();
            let mut tar = tar::Builder::new(Vec::new());
            tar.append(&header, io::empty()).unwrap();
            scan_layer(
                &mut tar.into_inner().unwrap().as_slice(),
                LIMIT,
                &mut Paths::new(),
            )
        };
        assert!(named("файл".as_bytes()).is_ok());
        for start in [
            b"\x1f\x8b\x08".as_slice(),
            b"\x28\xb5\x2f\xfd",
            b"\x5a\x2a\x4d\x18",
            b"\x04\x22\x4d\x18",
            b"BZh9",
            b"\xfd7zXZ",
        ] {
            assert!(named(start).is_err(), "{start:?}");
        }
    }

    #[test]
    fn reads_binary_attributes_by_their_recorded_length() {
        let records = pax_records(b"14 a.b=\x01\n\n=\x02\n\n10 size=1\n").unwrap();
        assert_eq!(
            records,
            [
                (b"a.b".as_slice(), b"\x01\n\n=\x02\n".as_slice()),
                (b"size", b"1")
            ]
        );
        for bad in [b"9 a=b\n".as_slice(), b"+6 a=b\n", b"6 a=bc", b"2 \n", b"x"] {
            assert!(pax_records(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn refuses_entries_hidden_in_an_old_style_directory() {
        let mut hidden = tar::Builder::new(Vec::new());
        hidden
            .append_pax_extensions([("GNU.sparse.size", b"1099511627776".as_slice())])
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_size(0);
        hidden.append_data(&mut header, "big", io::empty()).unwrap();
        let mut hidden = hidden.into_inner().unwrap();
        hidden.truncate(1536);
        let mut header = tar::Header::new_ustar();
        header.set_path("d/").unwrap();
        header.set_size(hidden.len() as u64);
        header.as_mut_bytes()[156] = 0;
        header.set_cksum();
        let mut tar = tar::Builder::new(Vec::new());
        tar.append(&header, hidden.as_slice()).unwrap();
        let data = tar.into_inner().unwrap();
        assert!(scan_layer(&mut data.as_slice(), LIMIT, &mut Paths::new()).is_err());
    }

    #[test]
    fn refuses_truncated_or_ambiguous_archives() {
        let data = layer(EntryType::Regular, 5, None);
        let file = image(&data, &sha(&data));
        file.set_len(1024).unwrap();
        assert!(Image::read(file, "tpl_mine", LIMIT).is_err());
        assert!(Image::read(tempfile::tempfile().unwrap(), "tpl_mine", LIMIT).is_err());
        let twice = save(&[("manifest.json", b"[]"), ("manifest.json", b"[]")]);
        assert!(Image::read(twice, "tpl_mine", LIMIT).is_err());
    }
}
