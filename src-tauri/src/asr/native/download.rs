use super::{worker_error, AsrError, Speech, MODEL_ARTIFACT};
use crate::{asr::LoadProgress, model_catalog::pinned_model};
use sha2::{Digest, Sha256};
use std::{io, path::Path};
use tokio::{io::AsyncWriteExt, sync::broadcast};

impl Speech {
    pub(in crate::asr) fn uses_bundled_runtime(&self) -> bool {
        self.bundled_runtime
    }

    pub(in crate::asr) async fn download_model(
        &self,
        progress: &broadcast::Sender<LoadProgress>,
    ) -> Result<(), AsrError> {
        let source = pinned_model("speech-cpp", self.model_id)
            .and_then(|model| model.source.as_ref())
            .ok_or(AsrError::Crashed)?;
        let (Some(revision), Some(filename)) = (&source.revision, &source.file) else {
            return Err(AsrError::Crashed);
        };
        self.fetch(&source.repo, revision, filename, |completed_bytes| {
            let _ = progress.send(LoadProgress {
                stage: "download".into(),
                model: Some(self.model_id.into()),
                completed_bytes: Some(completed_bytes),
                total_bytes: Some(self.model_size),
            });
        })
        .await
    }

    /// Downloads the file of the model slot, unless offline mode is on.
    pub(super) async fn fetch(
        &self,
        repo: &str,
        revision: &str,
        filename: &str,
        report: impl Fn(u64),
    ) -> Result<(), AsrError> {
        if self.offline_only {
            return Err(worker_error(
                "model_not_cached",
                "Offline mode requires the model already cached",
            ));
        }
        let (target, expected) = &self.artifacts[MODEL_ARTIFACT];
        let client = reqwest::Client::builder()
            .https_only(true)
            .connect_timeout(std::time::Duration::from_secs(20))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(network_error)?;
        let url = format!("https://huggingface.co/{repo}/resolve/{revision}/{filename}");
        report(0);
        let response = client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(network_error)?;
        stage_model(response, target, self.model_size, expected, report).await
    }
}

async fn stage_model(
    mut response: reqwest::Response,
    target: &Path,
    expected_size: u64,
    expected_digest: &str,
    report: impl Fn(u64),
) -> Result<(), AsrError> {
    let parent = target.parent().ok_or(AsrError::Crashed)?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(cache_error)?;
    let staged = tempfile::Builder::new()
        .prefix(".speech-model-")
        .tempfile_in(parent)
        .map_err(cache_error)?;
    let mut output = tokio::fs::File::from_std(staged.reopen().map_err(cache_error)?);
    let mut hash = Sha256::new();
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        size += chunk.len() as u64;
        if size > expected_size {
            return Err(invalid_model());
        }
        output.write_all(&chunk).await.map_err(cache_error)?;
        hash.update(&chunk);
        report(size);
    }
    if size != expected_size || format!("{:x}", hash.finalize()) != expected_digest {
        return Err(invalid_model());
    }
    output.sync_all().await.map_err(cache_error)?;
    drop(output);
    match staged.persist_noclobber(target) {
        Ok(_) => Ok(()),
        // The supervisor independently verifies the published winner.
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(cache_error(error.error)),
    }
}

fn invalid_model() -> AsrError {
    worker_error(
        "model_artifact_invalid",
        "Downloaded speech model failed verification",
    )
}

fn cache_error(_: io::Error) -> AsrError {
    worker_error(
        "speech_cpp_cache_unwritable",
        "Cannot write the native speech model cache",
    )
}

fn network_error(_: reqwest::Error) -> AsrError {
    worker_error(
        "hf_download_failed",
        "Could not download the pinned speech model",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Duration,
    };

    async fn fixture_response(bytes: &'static [u8]) -> reqwest::Response {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                connection.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
                assert!(request.len() <= 4096);
            }
            write!(
                connection,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            connection.write_all(bytes).unwrap();
        });
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap();
        server.join().unwrap();
        response
    }

    #[tokio::test]
    async fn only_verified_models_are_published_and_existing_files_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("model.gguf");
        let digest = format!("{:x}", Sha256::digest(b"good"));
        for bytes in [b"fake".as_slice(), b"too large", b"cut"] {
            let error = stage_model(fixture_response(bytes).await, &target, 4, &digest, |_| ())
                .await
                .unwrap_err();
            assert!(
                matches!(error, AsrError::Worker(error) if error.code == "model_artifact_invalid")
            );
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
        stage_model(fixture_response(b"good").await, &target, 4, &digest, |_| ())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"good");
        std::fs::write(&target, b"other process").unwrap();
        stage_model(fixture_response(b"good").await, &target, 4, &digest, |_| ())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"other process");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
