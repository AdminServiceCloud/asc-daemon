//! Staged tar.gz and ZIP creation and extraction for both file-manager transports.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use rustix::fs::{self as unix, AtFlags, FileType, Mode, OFlags, RenameFlags};
use tar::{Archive, Builder, Header};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

use super::{
    AppScope, ArchiveFormat, FileEntry, FileError, Result, SafePath, describe, in_pseudo_root,
    is_protected, path, scoped,
};

const MAX_ENTRIES: usize = 100_000;
const MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MAX_DEPTH: usize = 128;
// Also bound tar headers, alignment padding and trailing zero blocks.
const MAX_STREAM: u64 = MAX_BYTES + 256 * 1024 * 1024;
const MAX_EXTENSION: u64 = 64 * 1024;

fn invalid(message: impl ToString) -> FileError {
    FileError::InvalidArchive(message.to_string())
}

fn archive_path(raw: &str, scope: Option<&AppScope>) -> Result<SafePath> {
    let path = request_path(raw)?;
    let real = scoped(&path, scope)?;
    if in_pseudo_root(path.as_path()) || in_pseudo_root(&real) || is_protected(&real) {
        return Err(FileError::Protected(real));
    }
    Ok(path)
}

fn request_path(raw: &str) -> Result<SafePath> {
    let safe = SafePath::parse(raw)?;
    // Darwin exposes /tmp and /var through fixed aliases under /private.
    #[cfg(target_os = "macos")]
    if safe.as_path().starts_with("/tmp") || safe.as_path().starts_with("/var") {
        return SafePath::parse(&format!("/private{safe}"));
    }
    Ok(safe)
}

// Open each component relative to its already-open parent. A symlink swap
// after scope validation cannot redirect a subsequent open through it.
fn open_directory(path: &Path) -> Result<File> {
    let mut dir = File::open("/").map_err(|e| FileError::io(path, e))?;
    for name in path.iter().skip(1) {
        dir = open_child(&dir, name, true).map_err(|e| FileError::io(path, e))?;
    }
    Ok(dir)
}

fn open_child(dir: &File, name: &OsStr, directory: bool) -> io::Result<File> {
    let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    let file = File::from(unix::openat(dir, name, flags, Mode::empty())?);
    if !directory && !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

// A private staging directory keeps incomplete results invisible. Publishing
// must also refuse a competing creator that wins after the initial check.
fn publish(
    target: &Path,
    operation: impl FnOnce(&Path) -> Result<(u64, u32)>,
) -> Result<(FileEntry, u64, u32)> {
    let parent = target
        .parent()
        .ok_or_else(|| FileError::Protected(target.into()))?;
    let dir = open_directory(parent)?;
    let name = target.file_name().unwrap();
    match unix::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Err(FileError::Exists(target.into())),
        Err(rustix::io::Errno::NOENT) => {}
        Err(e) => return Err(FileError::io(target, e.into())),
    }
    // Keep staging and cleanup pinned to the same parent on Linux.
    #[cfg(target_os = "linux")]
    let parent = {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
    };
    let stage = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(|e| FileError::io(target, e))?;
    let staged = stage.path().join("result");
    let (bytes, files) = operation(&staged)?;
    let mut entry = describe(&staged)?;
    entry.name = name.to_string_lossy().into_owned();
    unix::renameat_with(unix::CWD, &staged, &dir, name, RenameFlags::NOREPLACE)
        .map_err(|e| FileError::io(target, e.into()))?;
    Ok((entry, bytes, files))
}

pub fn create_archive(
    raw_directory: &str,
    names: &[String],
    raw_archive_path: &str,
    format: ArchiveFormat,
    scope: Option<&AppScope>,
) -> Result<(FileEntry, u64, u32)> {
    let dir = request_path(raw_directory)?;
    let real = scoped(&dir, scope)?;
    if in_pseudo_root(&real) || in_pseudo_root(dir.as_path()) {
        return Err(FileError::Protected(real));
    }
    let source = open_directory(dir.as_path())?;
    let target = archive_path(raw_archive_path, scope)?;
    let mut selected = HashSet::new();
    if names.is_empty() {
        return Err(FileError::InvalidPath("select at least one entry".into()));
    }
    for name in names {
        let child = dir.child(name)?;
        if in_pseudo_root(child.as_path()) {
            return Err(FileError::Protected(child.as_path().into()));
        }
        if target.as_path().starts_with(child.as_path()) {
            return Err(FileError::DestinationInsideSource {
                source: child.as_path().into(),
                destination: target.as_path().into(),
            });
        }
        if !selected.insert(name) {
            return Err(FileError::InvalidPath("duplicate archive member".into()));
        }
    }

    publish(target.as_path(), |output| {
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(output)
            .map_err(|e| FileError::io(target.as_path(), e))?;
        let mut builder = match format {
            ArchiveFormat::TarGz => ArchiveWriter::Tar(Box::new(Builder::new(GzEncoder::new(
                file,
                Compression::default(),
            )))),
            ArchiveFormat::Zip => ArchiveWriter::Zip(Box::new(ZipWriter::new(file))),
        };
        let mut count = 0;
        for name in names {
            count += append_named(&mut builder, &source, Path::new(name), 1)
                .map_err(|e| FileError::io(&dir.as_path().join(name), e))?;
        }
        let bytes = builder
            .finish()
            .and_then(|f| f.metadata())
            .map_err(|e| FileError::io(target.as_path(), e))?
            .len();
        Ok((bytes, count))
    })
}

enum ArchiveWriter {
    Tar(Box<Builder<GzEncoder<File>>>),
    Zip(Box<ZipWriter<File>>),
}

impl ArchiveWriter {
    fn append(
        &mut self,
        relative: &Path,
        meta: &fs::Metadata,
        content: &mut impl Read,
    ) -> io::Result<()> {
        match self {
            Self::Tar(builder) => {
                let mut header = Header::new_gnu();
                header.set_metadata(meta);
                builder.append_data(&mut header, relative, content)?;
            }
            Self::Zip(writer) => {
                let name = relative.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "ZIP requires UTF-8 filenames")
                })?;
                let options = SimpleFileOptions::default();
                if meta.is_dir() {
                    writer.add_directory(name, options)?;
                } else {
                    writer.start_file(
                        name,
                        options
                            .compression_method(CompressionMethod::Deflated)
                            .large_file(meta.len() >= zip::ZIP64_BYTES_THR),
                    )?;
                    io::copy(content, writer)?;
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> io::Result<File> {
        match self {
            Self::Tar(builder) => builder.into_inner()?.finish(),
            Self::Zip(writer) => Ok(writer.finish()?),
        }
    }
}

/// Append only regular files and directories. Skip symlinks, FIFOs, sockets
/// and devices without opening them. Limit reads to the size seen at open.
fn append_named(
    builder: &mut ArchiveWriter,
    parent: &File,
    relative: &Path,
    depth: usize,
) -> io::Result<u32> {
    let name = relative.file_name().unwrap();
    let stat = unix::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if !matches!(kind, FileType::Directory | FileType::RegularFile) {
        return Ok(0);
    }
    if depth > MAX_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "archive nesting limit exceeded",
        ));
    }
    let file = open_child(parent, name, kind == FileType::Directory)?;
    let meta = file.metadata()?;
    if meta.is_file() {
        let mut content = file.take(meta.len());
        builder.append(relative, &meta, &mut content)?;
        if content.limit() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file shrank during archiving",
            ));
        }
        return Ok(1);
    }
    builder.append(relative, &meta, &mut io::empty())?;
    let mut count = 0;
    for entry in unix::Dir::read_from(&file)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name != "." && name != ".." {
            count += append_named(builder, &file, &relative.join(name), depth + 1)?;
        }
    }
    Ok(count)
}

pub fn extract_archive(
    raw_archive_path: &str,
    raw_destination: &str,
    scope: Option<&AppScope>,
) -> Result<(FileEntry, u64, u32)> {
    let archive = archive_path(raw_archive_path, scope)?;
    let target = archive_path(raw_destination, scope)?;
    let path = archive.as_path();
    let parent = open_directory(path.parent().unwrap())?;
    let file = open_child(&parent, path.file_name().unwrap(), false)
        .map_err(|e| FileError::io(path, e))?;
    publish(target.as_path(), |output| {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(output)
            .map_err(|e| FileError::io(target.as_path(), e))?;
        let mut reader = BufReader::new(file);
        match reader.fill_buf().map_err(|e| FileError::io(path, e))? {
            [0x1f, 0x8b, ..] => unpack_tar(reader, output),
            [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] => unpack_zip(reader, output),
            _ => Err(invalid("expected a gzip-compressed tar or ZIP archive")),
        }
    })
}

fn member_path(raw: &Path) -> Result<PathBuf> {
    let bytes = raw.as_os_str().as_bytes();
    if bytes.is_empty()
        || bytes.len() > path::MAX_PATH_BYTES
        || bytes.contains(&0)
        || bytes.contains(&b'\\')
        || bytes.get(1) == Some(&b':')
    {
        return Err(invalid("invalid archive member path"));
    }
    let mut path = PathBuf::new();
    for (index, part) in raw.components().enumerate() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name)
                if index < MAX_DEPTH && name.len() <= path::MAX_COMPONENT_BYTES =>
            {
                path.push(name)
            }
            _ => return Err(invalid("unsafe or excessively deep archive member path")),
        }
    }
    Ok(path)
}

// Use raw entries: tar's convenience iterator buffers extension payloads
// before returning an entry. Cap those allocations independently of file data.
fn extension_path(entry: &mut tar::Entry<'_, impl Read>) -> Result<Option<PathBuf>> {
    if entry.size() > MAX_EXTENSION {
        return Err(invalid("archive extension too large"));
    }
    let mut data = Vec::new();
    entry.read_to_end(&mut data).map_err(invalid)?;
    if entry.header().entry_type().is_gnu_longname() {
        let bytes = data.strip_suffix(&[0]).unwrap_or(&data);
        return member_path(Path::new(OsStr::from_bytes(bytes))).map(Some);
    }
    let mut path = None;
    for field in tar::PaxExtensions::new(&data) {
        let field = field.map_err(invalid)?;
        match field.key_bytes() {
            b"path" => {
                path = Some(member_path(Path::new(OsStr::from_bytes(
                    field.value_bytes(),
                )))?)
            }
            b"size" | b"linkpath" => return Err(invalid("unsupported PAX override")),
            key if key.starts_with(b"GNU.sparse") => {
                return Err(invalid("sparse files are unsupported"));
            }
            _ => {}
        }
    }
    Ok(path)
}

struct Extraction<'a> {
    root: &'a Path,
    bytes: u64,
    files: u32,
    directories: HashSet<PathBuf>,
}

impl<'a> Extraction<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            bytes: 0,
            files: 0,
            directories: HashSet::new(),
        }
    }

    fn write(
        &mut self,
        relative: &Path,
        directory: bool,
        size: u64,
        mut entry: impl Read,
    ) -> Result<()> {
        if !directory && relative.as_os_str().is_empty() {
            return Err(invalid("empty archive file name"));
        }
        let output = self.root;
        let target = output.join(relative);
        let dir = if directory {
            target.as_path()
        } else {
            target.parent().unwrap()
        };
        // Account for implicit directories as well: a single entry may create
        // a whole chain of otherwise uncounted ancestors.
        for parent in dir.ancestors().take_while(|p| *p != output) {
            if !self.directories.insert(parent.to_path_buf()) {
                break;
            }
            if self.directories.len() + self.files as usize > MAX_ENTRIES {
                return Err(invalid("too many extracted paths"));
            }
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| FileError::io(dir, e))?;
        if directory {
            if size != 0 || entry.read(&mut [0]).map_err(invalid)? != 0 {
                return Err(invalid("unexpected directory contents"));
            }
            return Ok(());
        }

        if size > MAX_BYTES - self.bytes
            || self.directories.len() + self.files as usize >= MAX_ENTRIES
        {
            return Err(invalid(
                "invalid file path or archive extraction limit exceeded",
            ));
        }
        // Never restore owner, group, permissions, xattrs or timestamps.
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)
            .map_err(|e| FileError::io(&target, e))?;
        if io::copy(&mut entry.take(size + 1), &mut file).map_err(invalid)? != size {
            return Err(invalid("file size mismatch"));
        }
        self.bytes += size;
        self.files += 1;

        Ok(())
    }
}

fn unpack_tar(input: impl BufRead, output: &Path) -> Result<(u64, u32)> {
    let gzip = GzDecoder::new(input);
    let mut tar = Archive::new(gzip.take(MAX_STREAM));
    let mut extraction = Extraction::new(output);
    let mut next_path = None;
    let mut pending = false;
    for (index, entry) in tar.entries().map_err(invalid)?.raw(true).enumerate() {
        if index >= MAX_ENTRIES {
            return Err(invalid("too many archive entries"));
        }
        let mut entry = entry.map_err(invalid)?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_pax_local_extensions() {
            if pending {
                return Err(invalid("multiple extensions for one member"));
            }
            next_path = extension_path(&mut entry)?;
            pending = true;
            continue;
        }
        if !(kind.is_dir() || kind.is_file()) || (kind.is_dir() && entry.size() != 0) {
            return Err(invalid("only directories and regular files are supported"));
        }
        pending = false;
        let relative = match next_path.take() {
            Some(path) => path,
            None => member_path(&entry.path().map_err(invalid)?)?,
        };
        extraction.write(&relative, kind.is_dir(), entry.size(), entry)?;
    }
    if pending {
        return Err(invalid("extension without an archive member"));
    }
    // tar stops at the first zero header. Consume the remaining padding to
    // verify gzip's checksum and length, rejecting trailing payloads.
    let mut stream = tar.into_inner();
    let mut block = [0; 512];
    stream.read_exact(&mut block).map_err(invalid)?;
    if block != [0; 512] {
        return Err(invalid("missing tar end marker"));
    }
    loop {
        let n = stream.read(&mut block).map_err(invalid)?;
        if n == 0 {
            break;
        }
        if block[..n].iter().any(|b| *b != 0) {
            return Err(invalid("unexpected trailing data"));
        }
    }
    if stream.limit() == 0
        || !stream
            .into_inner()
            .into_inner()
            .fill_buf()
            .map_err(invalid)?
            .is_empty()
    {
        return Err(invalid("oversized stream or trailing compressed data"));
    }
    Ok((extraction.bytes, extraction.files))
}

// ZipArchive indexes the entire central directory in memory. Inspect the
// classic end record and, when present, its ZIP64 counterpart before parsing.
fn check_zip_directory(reader: &mut BufReader<File>) -> Result<()> {
    const END_SIZE: usize = 22;
    const MAX_DIRECTORY: u64 = 32 * 1024 * 1024;
    let length = reader.get_ref().metadata().map_err(invalid)?.len();
    let start = length.saturating_sub(END_SIZE as u64 + u64::from(u16::MAX));
    reader.seek(SeekFrom::Start(start)).map_err(invalid)?;
    let mut tail = Vec::new();
    reader
        .take(length - start)
        .read_to_end(&mut tail)
        .map_err(invalid)?;
    let end = tail
        .windows(END_SIZE)
        .rposition(|w| w.starts_with(b"PK\x05\x06"))
        .ok_or_else(|| invalid("missing ZIP directory"))?;
    let footer = &tail[end..];
    let u16_field = |pos| u16::from_le_bytes([footer[pos], footer[pos + 1]]);
    if footer.len() != END_SIZE + usize::from(u16_field(20)) {
        return Err(invalid("invalid ZIP comment length"));
    }
    let footer_start = start + end as u64;
    let mut count = u64::from(u16_field(10));
    let mut size = u64::from(u32::from_le_bytes(footer[12..16].try_into().unwrap()));
    let mut directory_start = u64::from(u32::from_le_bytes(footer[16..20].try_into().unwrap()));
    let mut directory_end = footer_start;
    if footer_start >= 20 {
        let mut locator = [0; 20];
        reader
            .seek(SeekFrom::Start(footer_start - 20))
            .map_err(invalid)?;
        reader.read_exact(&mut locator).map_err(invalid)?;
        if locator.starts_with(b"PK\x06\x07") {
            directory_end = u64::from_le_bytes(locator[8..16].try_into().unwrap());
            if directory_end.checked_add(56) != Some(footer_start - 20) {
                return Err(invalid("invalid or extended ZIP64 footer"));
            }
            let mut record = [0; 56];
            reader
                .seek(SeekFrom::Start(directory_end))
                .map_err(invalid)?;
            reader.read_exact(&mut record).map_err(invalid)?;
            if !record.starts_with(b"PK\x06\x06") {
                return Err(invalid("missing ZIP64 footer"));
            }
            count = u64::from_le_bytes(record[32..40].try_into().unwrap());
            size = u64::from_le_bytes(record[40..48].try_into().unwrap());
            directory_start = u64::from_le_bytes(record[48..56].try_into().unwrap());
        }
    }
    if count > MAX_ENTRIES as u64
        || size > MAX_DIRECTORY
        || directory_start.checked_add(size) != Some(directory_end)
    {
        return Err(invalid("ZIP directory exceeds extraction limits"));
    }
    reader.rewind().map_err(invalid)?;
    Ok(())
}

fn unpack_zip(mut reader: BufReader<File>, output: &Path) -> Result<(u64, u32)> {
    check_zip_directory(&mut reader)?;
    let mut archive = ZipArchive::new(reader).map_err(invalid)?;
    if archive.len() > MAX_ENTRIES
        || archive.has_duplicate_names()
        || archive.has_overlapping_entries().map_err(invalid)?
    {
        return Err(invalid("too many, duplicate or overlapping ZIP entries"));
    }
    let mut extraction = Extraction::new(output);
    let mut names = HashSet::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(invalid)?;
        let directory = entry.is_dir();
        let kind = entry.unix_mode().unwrap_or_default() & 0o170000;
        let expected = if directory { 0o040000 } else { 0o100000 };
        if entry.encrypted()
            || entry.is_symlink()
            || (kind != 0 && kind != expected)
            || !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
        {
            return Err(invalid(
                "unsupported ZIP member type, encryption or compression",
            ));
        }
        let name = entry.name().map_err(invalid)?;
        let relative = member_path(Path::new(name.as_ref()))?;
        if !names.insert(relative.clone()) {
            return Err(invalid("duplicate ZIP member"));
        }
        extraction.write(&relative, directory, entry.size(), entry)?;
    }
    Ok((extraction.bytes, extraction.files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use tar::EntryType;

    fn path(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn fixture(name: &[u8], kind: EntryType, size: u64) -> Vec<u8> {
        let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = Header::new_gnu();
        header.set_size(2);
        builder
            .append_data(&mut header, "first", &b"ok"[..])
            .unwrap();
        let mut header = Header::new_gnu();
        header.set_size(size);
        header.set_entry_type(kind);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name);
        header.set_cksum();
        builder.append(&header, io::empty()).unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn round_trip_skips_links_and_sockets_and_preserves_empty_directories() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let tree = "папка";
        let source = dir.join(tree);
        fs::create_dir_all(source.join("empty")).unwrap();
        let long = "x".repeat(150);
        fs::write(source.join(&long), b"payload").unwrap();
        symlink("/etc/passwd", source.join("link")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(source.join("socket")).unwrap();
        for (format, name) in [
            (ArchiveFormat::TarGz, "out.tgz"),
            (ArchiveFormat::Zip, "out.zip"),
        ] {
            let archive = dir.join(name);
            let destination = dir.join(format!("{name}.restored"));
            let (entry, bytes, files) =
                create_archive(path(dir), &[tree.into()], path(&archive), format, None).unwrap();
            assert_eq!(files, 1);
            assert_eq!(entry.mode, 0o600);
            assert_eq!(bytes, fs::metadata(&archive).unwrap().len());
            let (entry, bytes, files) =
                extract_archive(path(&archive), path(&destination), None).unwrap();
            assert_eq!((bytes, files), (7, 1));
            assert_eq!(entry.name, format!("{name}.restored"));
            assert_eq!(entry.mode, 0o700);
            assert!(destination.join(tree).join("empty").is_dir());
            assert_eq!(
                fs::read(destination.join(tree).join(&long)).unwrap(),
                b"payload"
            );
            assert_eq!(fs::read_dir(destination.join(tree)).unwrap().count(), 2);
            assert!(matches!(
                extract_archive(path(&archive), path(&destination), None),
                Err(FileError::Exists(_))
            ));
            assert!(archive.exists());
        }
    }

    #[test]
    fn zip_accepts_python_deflate_with_a_utf8_name_and_an_implicit_directory() {
        // Python zipfile.ZipFile.writestr("folder/проверка.txt", b"from python").
        let data =
            b"\x50\x4b\x03\x04\x14\x00\x00\x08\x08\x00\x5c\x40\x9d\x5d\xaa\x63\xc5\x33\x0d\x00\
            \x00\x00\x0b\x00\x00\x00\x1b\x00\x00\x00\x66\x6f\x6c\x64\x65\x72\x2f\xd0\xbf\xd1\
            \x80\xd0\xbe\xd0\xb2\xd0\xb5\xd1\x80\xd0\xba\xd0\xb0\x2e\x74\x78\x74\x4b\x2b\xca\
            \xcf\x55\x28\xa8\x2c\xc9\xc8\xcf\x03\x00\x50\x4b\x01\x02\x14\x03\x14\x00\x00\x08\
            \x08\x00\x5c\x40\x9d\x5d\xaa\x63\xc5\x33\x0d\x00\x00\x00\x0b\x00\x00\x00\x1b\x00\
            \x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x80\x01\x00\x00\x00\x00\x66\x6f\x6c\x64\
            \x65\x72\x2f\xd0\xbf\xd1\x80\xd0\xbe\xd0\xb2\xd0\xb5\xd1\x80\xd0\xba\xd0\xb0\x2e\
            \x74\x78\x74\x50\x4b\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00\x49\x00\x00\x00\x46\
            \x00\x00\x00\x00\x00";
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("sample.zip");
        let target = temp.path().join("output");
        fs::write(&archive, data).unwrap();
        let (_, bytes, files) = extract_archive(path(&archive), path(&target), None).unwrap();
        assert_eq!((bytes, files), (11, 1));
        assert_eq!(
            fs::read(target.join("folder/проверка.txt")).unwrap(),
            b"from python"
        );
    }

    fn zip_fixture() -> Vec<u8> {
        let mut writer = ZipWriter::new(io::Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for name in ["aa", "bb"] {
            writer.start_file(name, options).unwrap();
            writer.write_all(b"stored data").unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn zip_detects_stored_content_and_rejects_bad_metadata_and_checksums() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("input.tar.gz");
        let target = temp.path().join("extracted");
        let unpack = || extract_archive(path(&archive), path(&target), None);
        let data = zip_fixture();
        let end = data.len() - 22;
        let header = data.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();

        // Both local and central headers include the name.
        for name in [b"..", b"/x", b"aa"] {
            let mut bad = data.clone();
            for chunk in bad
                .windows(2)
                .enumerate()
                .filter_map(|(i, w)| (w == b"bb").then_some(i))
                .collect::<Vec<_>>()
            {
                bad[chunk..chunk + 2].copy_from_slice(name);
            }
            fs::write(&archive, bad).unwrap();
            assert!(unpack().is_err());
            assert!(!target.exists());
        }

        for offset in [header + 8, header + 16, header + 24, end + 12, end + 16] {
            let mut bad = data.clone();
            bad[offset] ^= 1;
            fs::write(&archive, bad).unwrap();
            assert!(unpack().is_err());
            assert!(!target.exists());
        }
        let mut link = ZipWriter::new(io::Cursor::new(Vec::new()));
        link.add_symlink("link", "../outside", SimpleFileOptions::default())
            .unwrap();
        fs::write(&archive, link.finish().unwrap().into_inner()).unwrap();
        assert!(unpack().is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        fs::write(&archive, &data).unwrap();
        let (_, bytes, files) = unpack().unwrap();
        assert_eq!((bytes, files), (22, 2));
        assert_eq!(fs::read(target.join("bb")).unwrap(), b"stored data");
    }

    #[test]
    fn creation_rejects_collisions_recursion_and_cleans_up_after_failure() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::create_dir(dir.join("tree")).unwrap();
        let create = |names: &[String], target: &str| {
            create_archive(
                path(dir),
                names,
                path(&dir.join(target)),
                ArchiveFormat::TarGz,
                None,
            )
        };
        let names = ["tree".into()];
        fs::write(dir.join("original"), b"keep").unwrap();
        assert!(matches!(
            create(&names, "original"),
            Err(FileError::Exists(_))
        ));
        assert_eq!(fs::read(dir.join("original")).unwrap(), b"keep");
        assert!(matches!(
            create(&names, "tree/new.tgz"),
            Err(FileError::DestinationInsideSource { .. })
        ));
        assert!(create(&["tree".into(), "missing".into()], "new.tgz").is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        assert_eq!(fs::read_dir(dir.join("tree")).unwrap().count(), 0);
    }

    #[test]
    fn extraction_rejects_unsafe_members_and_rolls_back_even_after_a_valid_file() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let source = dir.join("archive");
        let destination = dir.join("unpacked");
        let mut corrupt = fixture(b"second", EntryType::Regular, 0);
        let trailer = corrupt.len() - 8;
        corrupt[trailer] ^= 1;
        for data in [
            fixture(b"../escape", EntryType::Regular, 0),
            fixture(b"/absolute", EntryType::Regular, 0),
            fixture(b"sub/../../escape", EntryType::Regular, 0),
            fixture(b"link", EntryType::Symlink, 0),
            fixture(b"hard", EntryType::Link, 0),
            fixture(b"fifo", EntryType::Fifo, 0),
            fixture(b"extension", EntryType::GNULongName, MAX_EXTENSION + 1),
            fixture(b"huge", EntryType::Regular, MAX_BYTES),
            fixture(b"first", EntryType::Regular, 0),
            corrupt,
            b"not gzip".to_vec(),
        ] {
            fs::write(&source, data).unwrap();
            assert!(extract_archive(path(&source), path(&destination), None).is_err());
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
            assert!(!destination.exists());
        }
        assert!(member_path(Path::new(&"a/".repeat(MAX_DEPTH + 1))).is_err());
    }

    #[test]
    fn archives_confine_inputs_and_outputs_and_refuse_symlink_targets() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = home.path();
        let scope = AppScope::new(vec![dir.to_owned()]).unwrap();
        let archive = dir.join("input.tgz");
        fs::write(&archive, fixture(b"second", EntryType::Regular, 0)).unwrap();
        let other = outside.path().join("outside");
        let output = dir.join("restored");
        let extract = |src: &Path, dst: &Path| extract_archive(path(src), path(dst), Some(&scope));
        assert!(matches!(
            extract(&other, &output),
            Err(FileError::OutsideScope(_))
        ));
        assert!(matches!(
            extract(&archive, &other),
            Err(FileError::OutsideScope(_))
        ));
        assert!(matches!(
            create_archive(
                path(dir),
                &["input.tgz".into()],
                path(&other),
                ArchiveFormat::TarGz,
                Some(&scope)
            ),
            Err(FileError::OutsideScope(_))
        ));
        symlink(&archive, dir.join("link")).unwrap();
        symlink(outside.path(), dir.join("outside")).unwrap();
        assert!(extract(&dir.join("link"), &output).is_err());
        assert!(extract(&archive, &dir.join("outside/result")).is_err());
        assert!(extract_archive(path(&archive), path(&dir.join("outside/result")), None).is_err());
        assert!(extract_archive("/proc/cpuinfo", path(&output), None).is_err());
        assert!(extract_archive(path(&archive), "/etc", None).is_err());
        assert!(!output.exists());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}
