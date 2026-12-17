//! Receive independently of the DB queue/JSON workers. Queue completed file
//! handles, not multi-MiB buffers. Only the consumer materializes a payload.
use std::{
    fs::File,
    io::{Read, Seek},
    sync::Arc,
};

use axum::body::Body;
use futures_util::StreamExt;
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::error::{Error, Result};

use crate::readback::Receipt;

pub(crate) enum Spool {
    Small(Vec<u8>),
    File(File, Receipt),
}

impl Spool {
    pub async fn receive(
        body: Body,
        dir: Arc<crate::directory::Directory>,
        max: usize,
    ) -> Result<Self> {
        let mut small = Vec::new();
        let mut file: Option<BufWriter<tokio::fs::File>> = None;
        let mut hash = blake3::Hasher::new();
        let mut len = 0;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::Bad("Incomplete body"))?;
            if chunk.len() > max - len {
                return Err(Error::TooLarge);
            }
            len += chunk.len();
            if len <= 8192 {
                small.extend_from_slice(&chunk);
                continue;
            }
            let f = match &mut file {
                Some(f) => f,
                None => {
                    let lease = dir.clone();
                    let f = crate::storage_job(move || -> std::io::Result<File> {
                        let (file, name) = lease.temp_file()?.into_parts();
                        name.close()?;
                        Ok(file)
                    })
                    .await
                    .map_err(|_| Error::Internal)??;
                    let f = file.insert(BufWriter::with_capacity(
                        64 * 1024,
                        tokio::fs::File::from_std(f),
                    ));
                    hash.update(&small);
                    f.write_all(&small).await?;
                    f
                }
            };
            hash.update(&chunk);
            f.write_all(&chunk).await?;
        }
        if let Some(mut file) = file {
            file.flush().await?;
            Ok(Self::File(
                file.into_inner().into_std().await,
                Receipt {
                    length: len as u64,
                    hash: hash.finalize(),
                },
            ))
        } else {
            Ok(Self::Small(small))
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Small(v) => v.len(),
            Self::File(_, receipt) => receipt.length as usize,
        }
    }

    /// Called only by the journal worker on its blocking thread.
    pub fn into_bytes(self) -> Result<Vec<u8>> {
        match self {
            Self::Small(v) => Ok(v),
            Self::File(mut f, receipt) => {
                f.rewind()?;
                let mut v = vec![0; receipt.length as usize];
                f.read_exact(&mut v)?;
                if f.metadata()?.len() != receipt.length || !receipt.matches(v.as_slice())? {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "upload spool changed after receipt",
                    )
                    .into());
                }
                Ok(v)
            }
        }
    }
}
