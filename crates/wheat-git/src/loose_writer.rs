//! Publish standard loose Git objects without reopening their write paths.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write as _},
};

use flate2::{Compression, write::ZlibEncoder};
use wheat_store::PrivateDirectory;

pub(super) struct LooseWriter {
    objects: PrivateDirectory,
    encoder: ZlibEncoder<Output>,
    temporary: String,
}

#[derive(Default)]
struct Output(Option<File>);

impl io::Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Some(file) => file.write(bytes),
            None => Ok(bytes.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl LooseWriter {
    pub(super) fn in_repository(repository: &PrivateDirectory) -> io::Result<Self> {
        Ok(Self {
            objects: repository.open_child(OsStr::new("objects"))?,
            encoder: ZlibEncoder::new(Output::default(), Compression::default()),
            temporary: format!(".wheat-object-{}.tmp", uuid::Uuid::now_v7()),
        })
    }

    pub(super) fn write(
        &mut self,
        hash: gix::hash::Kind,
        kind: gix::objs::Kind,
        size: u64,
        source: &mut dyn Read,
        known: Option<gix::ObjectId>,
    ) -> io::Result<gix::ObjectId> {
        let temporary = OsStr::new(&self.temporary);
        let file = self.objects.create_file(temporary)?;
        self.encoder.get_mut().0 = Some(file);
        let result = (|| {
            let header = gix::objs::encode::loose_header(kind, size);
            let mut source = source.take(size);
            let id = if let Some(id) = known {
                self.encoder.write_all(&header)?;
                io::copy(&mut source, &mut self.encoder)?;
                id
            } else {
                let mut stream = gix::hash::io::Write::new(&mut self.encoder, hash);
                stream.write_all(&header)?;
                io::copy(&mut source, &mut stream)?;
                stream.hash.try_finalize().map_err(io::Error::other)?
            };
            if source.limit() != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short Git object",
                ));
            }
            if source.into_inner().read(&mut [0])? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "long Git object",
                ));
            }
            drop(self.encoder.reset(Output::default())?);
            let mut hex = [0u8; 64];
            let hex = hex::encode_to_slice(id.as_bytes(), &mut hex[..id.as_bytes().len() * 2])
                .map(|()| {
                    std::str::from_utf8(&hex[..id.as_bytes().len() * 2]).expect("hex is ASCII")
                })
                .map_err(io::Error::other)?;
            let (shard, leaf) = hex.split_at(2);
            let shard = self.objects.provision_child(OsStr::new(shard), false)?;
            let leaf = OsStr::new(leaf);
            match self.objects.install_into(temporary, &shard, leaf) {
                Ok(()) => Ok(id),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    shard.read_file(leaf)?;
                    self.objects.unlink(temporary)?;
                    Ok(id)
                }
                Err(error) => Err(error),
            }
        })();
        if result.is_err() {
            // Detach before reset: there may be an I/O error on this file, and
            // the discarded stream must not affect the next object.
            self.encoder.get_mut().0.take();
            if self.encoder.reset(Output::default()).is_err() {
                self.encoder = ZlibEncoder::new(Output::default(), Compression::default());
            }
            let _ = self.objects.unlink(temporary);
        }
        result
    }
}
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use gix::objs::Kind::Blob;

    #[test]
    fn publishes_standard_objects_through_the_held_directory_and_recovers_after_short_input() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("repo.git");
        let repo = gix::init_bare(&path).unwrap();
        let held = PrivateDirectory::open(&path, false).unwrap();
        let mut writer = LooseWriter::in_repository(&held).unwrap();
        let moved = temp.path().join("moved.git");
        std::fs::rename(&path, &moved).unwrap();
        gix::init_bare(&path).unwrap();
        let hash = repo.object_hash();
        let bytes = b"one standard loose Git object".as_slice();
        let size = bytes.len() as u64;
        assert_eq!(
            writer
                .write(hash, Blob, size + 1, &mut &*bytes, None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            writer
                .write(hash, Blob, size - 1, &mut &*bytes, None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let expected = gix::objs::compute_hash(hash, Blob, bytes).unwrap();
        assert_eq!(
            writer.write(hash, Blob, size, &mut &*bytes, None).unwrap(),
            expected
        );
        assert_eq!(
            writer
                .write(hash, Blob, size, &mut &*bytes, Some(expected))
                .unwrap(),
            expected
        );
        let original = gix::open(moved).unwrap();
        assert_eq!(original.find_blob(expected).unwrap().data, bytes);
        assert!(
            gix::open(&path)
                .unwrap()
                .try_find_object(expected)
                .unwrap()
                .is_none()
        );
        assert!(
            !original
                .git_dir()
                .join("objects")
                .join(&writer.temporary)
                .exists()
        );
    }
}
