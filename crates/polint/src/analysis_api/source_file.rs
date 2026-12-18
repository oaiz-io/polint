//! Source-file spine shared by frontends and the host fact database.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crate::internal_core::{FileId, Language, SourceTextIndex, Span, span_from_byte_range};

#[derive(Debug, Default)]
struct LazySourceIndex {
    text_index: OnceLock<SourceTextIndex>,
    line_count: OnceLock<usize>,
    non_empty_line_count: OnceLock<usize>,
}

/// A discovered source file loaded into the analysis database.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SourceFile {
    pub id: FileId,
    pub path: PathBuf,
    pub relative_path: String,
    pub language: Language,
    pub source: Arc<str>,
    pub content_hash: String,
    source_index: Arc<LazySourceIndex>,
}
impl SourceFile {
    // Keep small batches together to avoid worker wakeups and allocating
    // separate scratch buffers. A few large files still benefit from splitting.
    #[cfg(feature = "engine")]
    pub(crate) fn small_batch(files: &[&Self]) -> bool {
        files.len() < 16 && files.iter().map(|file| file.byte_count()).sum::<usize>() <= 256 * 1024
    }

    /// Constructs a discovered source file from its complete fields.
    pub fn new(
        id: FileId,
        path: PathBuf,
        relative_path: String,
        language: Language,
        source: Arc<str>,
        content_hash: String,
    ) -> Self {
        Self {
            id,
            path,
            relative_path,
            language,
            source,
            content_hash,
            source_index: Arc::new(LazySourceIndex::default()),
        }
    }

    #[cfg(not(feature = "engine"))]
    pub(crate) fn new_thin(
        id: FileId,
        path: PathBuf,
        relative_path: String,
        language: Language,
        source: Arc<str>,
        content_hash: String,
    ) -> Self {
        Self::new(id, path, relative_path, language, source, content_hash)
    }

    pub(crate) fn clone_with_id(&self, id: FileId) -> Self {
        Self {
            id,
            path: self.path.clone(),
            relative_path: self.relative_path.clone(),
            language: self.language,
            source: Arc::clone(&self.source),
            content_hash: self.content_hash.clone(),
            source_index: Arc::clone(&self.source_index),
        }
    }

    pub(crate) fn span_from_byte_range(&self, start_byte: usize, end_byte: usize) -> Span {
        let index = self
            .source_index
            .text_index
            .get_or_init(|| SourceTextIndex::new(&self.source));
        span_from_byte_range(self.id, &self.source, index, start_byte, end_byte)
    }

    pub(crate) fn byte_count(&self) -> usize {
        self.source.len()
    }

    pub(crate) fn line_count(&self) -> usize {
        *self.source_index.line_count.get_or_init(|| {
            if let Some(index) = self.source_index.text_index.get() {
                return index.line_count();
            }
            if self.source.is_empty() {
                return 0;
            }
            let newlines = self
                .source
                .as_bytes()
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            newlines + 1 - usize::from(self.source.ends_with('\n'))
        })
    }

    pub(crate) fn non_empty_line_count(&self) -> usize {
        *self.source_index.non_empty_line_count.get_or_init(|| {
            self.source
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count()
        })
    }
}
