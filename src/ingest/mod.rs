use crate::catalog::{Catalog, CatalogError, FaultPoint};
use crate::model::{Document, Generation};

#[derive(Default)]
pub struct DocumentBatch {
    documents: Vec<Document>,
}

impl DocumentBatch {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn from_documents(documents: Vec<Document>) -> Self {
        Self { documents }
    }
    pub fn push(&mut self, document: Document) {
        self.documents.push(document);
    }
    pub fn len(&self) -> usize {
        self.documents.len()
    }
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }
    pub fn documents(&self) -> &[Document] {
        &self.documents
    }
    pub fn into_documents(self) -> Vec<Document> {
        self.documents
    }
}

impl From<Vec<Document>> for DocumentBatch {
    fn from(documents: Vec<Document>) -> Self {
        Self { documents }
    }
}

impl FromIterator<Document> for DocumentBatch {
    fn from_iter<I: IntoIterator<Item = Document>>(iter: I) -> Self {
        Self {
            documents: iter.into_iter().collect(),
        }
    }
}

/// A mixed batch of stable-key inserts and replacements. This is the batch
/// type used by [`IndexWriter::upsert`]; it is intentionally the same container
/// as [`DocumentBatch`] so existing batch builders keep working.
pub type UpsertBatch = DocumentBatch;

#[derive(Clone)]
pub struct IndexWriter {
    catalog: Catalog,
}

impl IndexWriter {
    pub fn new(catalog: Catalog) -> Self {
        Self { catalog }
    }
    /// Commit a [`DocumentBatch`] through the catalog's stable-key batch path.
    ///
    /// The batch may mix new keys and replacements of existing stable keys;
    /// the whole batch publishes atomically as one generation. This is
    /// equivalent to [`IndexWriter::upsert`]. Use [`IndexWriter::commit_strict`]
    /// to keep the original add-only contract that rejects live keys.
    pub fn commit(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.catalog.add_documents(batch.into_documents())
    }
    pub fn commit_with_fault(
        &self,
        batch: DocumentBatch,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        self.catalog
            .add_documents_with_fault(batch.into_documents(), fault)
    }

    /// Strict add-only commit: every key must be new to the visible index;
    /// existing live keys produce [`CatalogError::Conflict`].
    pub fn commit_strict(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.catalog.add_documents_strict(batch.into_documents())
    }

    /// Fault-injecting variant of [`IndexWriter::commit_strict`].
    pub fn commit_strict_with_fault(
        &self,
        batch: DocumentBatch,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        self.catalog
            .add_documents_strict_with_fault(batch.into_documents(), fault)
    }

    /// Atomically commit a mixed batch of inserts and stable-key replacements.
    /// Each key appears at most once in the batch; on success the new
    /// generation exposes exactly one complete version per key.
    pub fn upsert(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.catalog.upsert_documents(batch.into_documents())
    }

    /// Fault-injecting variant of [`IndexWriter::upsert`].
    pub fn upsert_with_fault(
        &self,
        batch: DocumentBatch,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        self.catalog
            .upsert_documents_with_fault(batch.into_documents(), fault)
    }

    /// Convenience overload accepting a plain document vector.
    pub fn upsert_documents(&self, documents: Vec<Document>) -> Result<Generation, CatalogError> {
        self.catalog.upsert_documents(documents)
    }

    /// Batch-named alias for [`IndexWriter::upsert`].
    pub fn upsert_batch(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.upsert(batch)
    }

    /// Vector-named alias for [`IndexWriter::upsert_documents`].
    pub fn replace_documents(&self, documents: Vec<Document>) -> Result<Generation, CatalogError> {
        self.upsert_documents(documents)
    }

    /// Optimistic-conflict variant: succeeds only at `base_generation`.
    pub fn upsert_at(
        &self,
        base_generation: Generation,
        batch: DocumentBatch,
    ) -> Result<Generation, CatalogError> {
        self.catalog
            .upsert_documents_at(base_generation, batch.into_documents())
    }

    /// Alias for [`IndexWriter::upsert`].
    pub fn replace(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.upsert(batch)
    }

    /// Fault-injecting alias for [`IndexWriter::upsert_with_fault`].
    pub fn replace_with_fault(
        &self,
        batch: DocumentBatch,
        fault: FaultPoint,
    ) -> Result<Generation, CatalogError> {
        self.upsert_with_fault(batch, fault)
    }

    /// Alias for [`IndexWriter::upsert`].
    pub fn update(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.upsert(batch)
    }

    /// Alias for [`IndexWriter::upsert`].
    pub fn put(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.upsert(batch)
    }

    /// Alias for [`IndexWriter::upsert`] using write wording.
    pub fn write(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.upsert(batch)
    }

    /// Alias for [`IndexWriter::upsert`] using apply-batch wording.
    pub fn apply(&self, batch: DocumentBatch) -> Result<Generation, CatalogError> {
        self.upsert(batch)
    }

    pub fn delete<I, S>(&self, keys: I) -> Result<Generation, CatalogError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.catalog.delete_keys(keys)
    }
}
