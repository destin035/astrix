use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

mod lz4;
pub(crate) const BLOCK: usize = 64 * 1024;
const MAGIC: &[u8; 8] = b"ASTRIXBZ";
const HEADER_LEN: u64 = 12;
const ENTRY_FIXED_LEN: u64 = 10;
const MAX_KEY_LEN: usize = 251;

// A key is a single filename component; reserve space for the ".bin" suffix.
fn valid_key(key: &str) -> bool {
    (1..=MAX_KEY_LEN).contains(&key.len())
        && key.as_bytes()[0].is_ascii_alphanumeric()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn open_input(path: &Path) -> io::Result<File> {
    if !fs::metadata(path).map_err(|e| at(path, e))?.is_file() {
        return Err(invalid(format!(
            "{}: expected a regular file",
            path.display()
        )));
    }
    File::open(path).map_err(|e| at(path, e))
}

fn new_output(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = BufWriter::new(File::create_new(path).map_err(|e| at(path, e))?);
    if let Err(e) = write(&mut file).and_then(|_| file.flush()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(at(path, e));
    }
    Ok(())
}

fn copy_bytes(input: &mut impl Read, output: &mut impl Write, length: u64) -> io::Result<()> {
    if io::copy(&mut input.take(length), output)? != length {
        return Err(invalid("truncated firmware image"));
    }
    Ok(())
}

struct Block {
    offset: u64,
    stored: u32,
}
struct Entry {
    blocks: Vec<Block>,
    key: String,
    offset: u64,
    stored: u64,
    length: u64,
}

impl Entry {
    fn write(&self, output: &mut impl Write) -> io::Result<()> {
        output.write_all(&(self.key.len() as u16).to_le_bytes())?;
        output.write_all(self.key.as_bytes())?;
        output.write_all(&self.length.to_le_bytes())
    }
}

enum Source {
    File(File),
    Previous(u64),
}
struct Input {
    entry: Entry,
    source: Source,
}

fn inputs(specs: &[&str]) -> io::Result<Vec<Input>> {
    let mut result = Vec::new();
    let mut keys = HashSet::new();
    for spec in specs {
        let (key, path) = spec
            .split_once('=')
            .ok_or_else(|| invalid("expected key=file"))?;
        if !valid_key(key) {
            return Err(invalid(format!("invalid firmware key: {key:?}")));
        }
        if !keys.insert(key) {
            return Err(invalid(format!("duplicate firmware key: {key}")));
        }
        let file = open_input(Path::new(path))?;
        let length = file.metadata()?.len();
        result.push(Input {
            entry: Entry {
                blocks: Vec::new(),
                key: key.into(),
                offset: 0,
                stored: 0,
                length,
            },
            source: Source::File(file),
        });
    }
    Ok(result)
}
fn write_archive(
    out: &mut BufWriter<File>,
    members: Vec<Input>,
    mut old: Option<&mut BufReader<File>>,
) -> io::Result<()> {
    let count = u32::try_from(members.len()).map_err(|_| invalid("too many firmware images"))?;
    out.write_all(MAGIC)?;
    out.write_all(&count.to_le_bytes())?;
    let mut raw = vec![0; BLOCK];
    let mut coded = Vec::with_capacity(BLOCK);
    let mut table = vec![0; 1 << 16];
    for m in members {
        m.entry.write(out)?;
        match m.source {
            Source::File(mut file) => {
                let mut left = m.entry.length;
                while left > 0 {
                    let n = left.min(BLOCK as u64) as usize;
                    let block = &mut raw[..n];
                    file.read_exact(block)?;
                    let payload = if block.iter().all(|&b| b == 0) {
                        &[][..]
                    } else {
                        lz4::encode(block, &mut table, &mut coded);
                        if coded.len() < n { &coded } else { &*block }
                    };
                    out.write_all(&(payload.len() as u32).to_le_bytes())?;
                    out.write_all(payload)?;
                    left -= n as u64;
                }
                if file.metadata()?.len() != m.entry.length {
                    return Err(invalid("input size changed"));
                }
            }
            Source::Previous(offset) => {
                let f = old.as_deref_mut().expect("existing archive");
                f.seek(SeekFrom::Start(offset))?;
                copy_bytes(f, out, m.entry.stored)?;
            }
        }
    }
    Ok(())
}
pub(super) fn create(path: &Path, specs: &[&str]) -> io::Result<()> {
    let sources = inputs(specs)?;
    new_output(path, |out| write_archive(out, sources, None))
}
pub(super) fn update(path: &Path, specs: &[&str]) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = File::open(parent)?;
    // A waiter may open the previous inode just before a concurrent rename.
    // Lock and recheck its identity; never lock the user's entire directory.
    let mut archive = loop {
        let candidate = open_input(path)?;
        candidate.lock()?;
        let named = path.symlink_metadata()?;
        if !named.is_file() {
            return Err(invalid("expected a regular firmware package"));
        }
        let locked = candidate.metadata()?;
        if (locked.dev(), locked.ino()) == (named.dev(), named.ino()) {
            break Archive::read_index(candidate).map_err(|e| at(path, e))?;
        }
    };
    let replacements = inputs(specs)?;
    let mut additions: Vec<Option<Input>> = replacements.into_iter().map(Some).collect();
    let mut members = Vec::new();
    for entry in archive.entries {
        if let Some(slot) = additions
            .iter_mut()
            .find(|m| m.as_ref().is_some_and(|m| m.entry.key == entry.key))
        {
            members.push(slot.take().unwrap());
        } else {
            let offset = entry.offset;
            members.push(Input {
                entry,
                source: Source::Previous(offset),
            });
        }
    }
    members.extend(additions.into_iter().flatten());
    // Create the temporary file exclusively, in the same directory as the target.
    let (tmp, file) = (0u64..)
        .find_map(|i| {
            let p = parent.join(format!(".astrix-fw-{}-{i}.tmp", std::process::id()));
            match File::create_new(&p) {
                Ok(f) => Some(Ok((p, f))),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .unwrap()?;
    let result = (|| {
        file.set_permissions(archive.file.get_ref().metadata()?.permissions())?;
        let mut out = BufWriter::new(file);
        write_archive(&mut out, members, Some(&mut archive.file))?;
        out.flush()?;
        out.get_ref().sync_all()?;
        drop(out);
        fs::rename(&tmp, path)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn bytes<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut data = [0; N];
    input.read_exact(&mut data)?;
    Ok(data)
}

struct Archive {
    file: BufReader<File>,
    entries: Vec<Entry>,
}

impl Archive {
    fn open(path: &Path) -> io::Result<Self> {
        let file = open_input(path)?;
        Self::read_index(file).map_err(|e| at(path, e))
    }

    fn read_index(input: File) -> io::Result<Self> {
        let size = input.metadata()?.len();
        let mut file = BufReader::new(input);
        if &bytes(&mut file)? != MAGIC {
            return Err(invalid("not an Astrix firmware package"));
        }
        let count = u32::from_le_bytes(bytes(&mut file)?);
        if count == 0 || u64::from(count) > size.saturating_sub(HEADER_LEN) / (ENTRY_FIXED_LEN + 1)
        {
            return Err(invalid("invalid firmware entry count"));
        }
        let mut entries = Vec::new();
        let mut keys = HashSet::new();
        for _ in 0..count {
            let n = usize::from(u16::from_le_bytes(bytes(&mut file)?));
            if !(1..=MAX_KEY_LEN).contains(&n) {
                return Err(invalid("invalid firmware key length"));
            }
            let mut key = vec![0; n];
            file.read_exact(&mut key)?;
            let key = String::from_utf8(key).map_err(|_| invalid("invalid firmware key"))?;
            if !valid_key(&key) || !keys.insert(key.clone()) {
                return Err(invalid(format!(
                    "duplicate or invalid firmware key: {key:?}"
                )));
            }
            let length = u64::from_le_bytes(bytes(&mut file)?);
            let offset = file.stream_position()?;
            if length.div_ceil(BLOCK as u64) > size.saturating_sub(offset) / 4 {
                return Err(invalid("invalid block count"));
            }
            let mut blocks = Vec::new();
            let mut left = length;
            while left > 0 {
                let n = left.min(BLOCK as u64);
                let stored = u32::from_le_bytes(bytes(&mut file)?) as u64;
                if stored > n {
                    return Err(invalid("invalid stored block length"));
                }
                blocks.push(Block {
                    offset: file.stream_position()?,
                    stored: stored as u32,
                });
                file.seek_relative(stored as i64)?;
                left -= n;
            }
            let end = file.stream_position()?;
            if end > size {
                return Err(invalid("truncated block"));
            }
            entries.push(Entry {
                blocks,
                key,
                offset,
                length,
                stored: end - offset,
            });
        }
        if file.stream_position()? != size {
            return Err(invalid("unexpected trailing data"));
        }
        Ok(Self { file, entries })
    }
}

pub(super) fn list(path: &Path) -> io::Result<()> {
    let archive = Archive::open(path)?;
    let mut out = io::stdout().lock();
    for entry in archive.entries {
        writeln!(out, "{}", entry.key)?;
    }
    Ok(())
}

pub(super) fn extract(path: &Path, key: Option<&str>, output: Option<&Path>) -> io::Result<()> {
    let mut archive = Archive::open(path)?;
    let mut selected = Vec::new();
    for entry in &archive.entries {
        if key.is_some_and(|key| key != entry.key) {
            continue;
        }
        let path = output
            .map(PathBuf::from)
            .unwrap_or_else(|| format!("{}.bin", entry.key).into());
        match path.symlink_metadata() {
            Ok(_) => return Err(at(&path, io::Error::from(ErrorKind::AlreadyExists))),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(at(&path, e)),
        }
        selected.push((entry, path));
    }
    if selected.is_empty() {
        return Err(invalid(format!(
            "firmware key not found: {}",
            key.unwrap_or_default()
        )));
    }
    for (entry, path) in selected {
        archive.file.seek(SeekFrom::Start(entry.offset))?;
        new_output(&path, |out| {
            let mut raw = vec![0; BLOCK];
            let mut left = entry.length;
            while left > 0 {
                let n = left.min(BLOCK as u64) as usize;
                let block = read_block(&mut archive.file, n)?;
                fill_block(&block, &mut raw[..n])?;
                out.write_all(&raw[..n])?;
                left -= n as u64;
            }
            Ok(())
        })?;
    }
    Ok(())
}

use std::sync::Arc;
pub(super) type Images = BTreeMap<String, Arc<Image>>;
pub(crate) struct Image {
    length: usize,
    blocks: Vec<Block>,
    file: Arc<File>,
}
impl Image {
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn block(&self, idx: usize, out: &mut [u8], scratch: &mut Vec<u8>) -> io::Result<()> {
        let offset = idx
            .checked_mul(BLOCK)
            .filter(|p| *p < self.length)
            .ok_or_else(|| invalid("image block outside range"))?;
        let n = (self.length - offset).min(BLOCK);
        if out.len() != n {
            return Err(invalid("wrong output length"));
        }
        use std::os::unix::fs::FileExt;
        let block = &self.blocks[idx];
        match block.stored as usize {
            0 => out.fill(0),
            stored if stored == n => self.file.read_exact_at(out, block.offset)?,
            stored => {
                scratch.resize(stored, 0);
                self.file.read_exact_at(scratch, block.offset)?;
                fill_block(scratch, out)?;
            }
        }
        Ok(())
    }
    pub fn unpack(&self) -> io::Result<Vec<u8>> {
        let mut out = vec![0; self.length];
        let mut scratch = Vec::new();
        for (i, b) in out.chunks_mut(BLOCK).enumerate() {
            self.block(i, b, &mut scratch)?;
        }
        Ok(out)
    }
}
fn read_block(input: &mut impl Read, n: usize) -> io::Result<Box<[u8]>> {
    let size = u32::from_le_bytes(bytes(input)?) as usize;
    if size > n {
        return Err(invalid("invalid block length"));
    }
    let mut b = vec![0; size].into_boxed_slice();
    input.read_exact(&mut b)?;
    Ok(b)
}
fn fill_block(b: &[u8], out: &mut [u8]) -> io::Result<()> {
    if b.is_empty() {
        out.fill(0);
    } else if b.len() == out.len() {
        out.copy_from_slice(b);
    } else if lz4::decode(b, out).is_none() {
        return Err(invalid("invalid LZ4 block"));
    }
    Ok(())
}
pub(super) fn load(path: &Path) -> io::Result<Images> {
    let archive = Archive::open(path)?;
    // update() replaces the directory entry atomically. One shared open file
    // pins this package revision even if it is replaced or removed.
    let file = Arc::new(archive.file.into_inner());
    archive
        .entries
        .into_iter()
        .map(|entry| {
            let length = usize::try_from(entry.length).map_err(|_| invalid("image too large"))?;
            Ok((
                entry.key,
                Arc::new(Image {
                    length,
                    blocks: entry.blocks,
                    file: file.clone(),
                }),
            ))
        })
        .collect()
}
