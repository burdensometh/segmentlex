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
    pub fn push(&mut self, document: Document) {
        self.documents.push(document);
    }
    pub fn len(&self) -> usize {
        self.documents.len()
    }
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }
    pub fn into_documents(self) -> Vec<Document> {
        self.documents
    }
}

#[derive(Clone)]
pub struct IndexWriter {
    catalog: Catalog,
}

impl IndexWriter {
    pub fn new(catalog: Catalog) -> Self {
        Self { catalog }
    }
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
    pub fn delete<I, S>(&self, keys: I) -> Result<Generation, CatalogError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.catalog.delete_keys(keys)
    }
}
