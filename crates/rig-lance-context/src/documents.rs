use std::collections::{BTreeSet, HashSet};

use chrono::Utc;
use lance_context_core::{
    DistanceMetric, LifecycleQueryOptions, MetadataFilter, ReadProjection, RecordFilters,
    Relationship,
};
use rig::{
    DynModel, Embed,
    embeddings::Embedding,
    vector_store::{
        InsertDocuments, VectorSearchIdResult, VectorSearchResult, VectorStoreError,
        VectorStoreIndex,
        request::{Filter, FilterError, VectorSearchRequest},
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::{DOCUMENT, JSON, Shared, TEXT, failed, row};

type Embedder = DynModel<rig::operation::Embedding>;

/// From the row of a further passage to the row that holds its document.
const PART_OF: &str = "part_of";

/// Names that are columns of the store and so can't be fields of a document.
const COLUMNS: [&str; 6] = [
    "bot_id",
    "content_type",
    "role",
    "session_id",
    "source",
    "tenant",
];

/// The documents of a store, for an agent to retrieve from.
///
/// A document is one row with its text and its first embedding. Every further
/// embedding is a row of its own that points to it, so a search finds a document
/// through any of its passages and still returns it once.
#[derive(Clone)]
pub struct Documents {
    store: Shared,
    model: Embedder,
    tenant: Option<String>,
    fields: BTreeSet<String>,
}

impl Documents {
    /// Reads and writes `store`, turning questions into vectors with `model`.
    ///
    /// The store has to rank by cosine or dot product. Rig's scores are
    /// similarities, higher is better, and a Euclidean distance is not one.
    pub async fn new(store: Shared, model: impl Into<Embedder>) -> Result<Self, VectorStoreError> {
        let model = model.into();
        let (metric, dims) = {
            let store = store.read().await;
            (store.distance_metric(), store.embedding_dim() as usize)
        };
        if metric == DistanceMetric::L2 {
            return Err(refused(
                "the store ranks by Euclidean distance; open it with cosine",
            ));
        }
        // A model that doesn't say how many numbers it makes says 0.
        let made = model.capabilities().ndims;
        if made != 0 && dims != made {
            return Err(refused(format!(
                "the store holds vectors of {dims} numbers, the model makes {made}"
            )));
        }
        Ok(Self {
            store,
            model,
            tenant: None,
            fields: BTreeSet::new(),
        })
    }

    /// Only this tenant's documents: what is inserted belongs to it, and nothing
    /// else is ever found.
    pub fn tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// The fields of a document that a search may filter by. They are stored
    /// beside the text; a filter on any other field is refused.
    pub fn filter_by<S: Into<String>>(
        mut self,
        fields: impl IntoIterator<Item = S>,
    ) -> Result<Self, FilterError> {
        for field in fields {
            let field = field.into();
            if COLUMNS.contains(&field.as_str()) {
                return Err(FilterError::Must(field, "not be a column's name".into()));
            }
            self.fields.insert(field);
        }
        Ok(self)
    }

    fn filters(&self, filter: Option<&Filter<Value>>) -> Result<RecordFilters, FilterError> {
        let mut filters = RecordFilters {
            source: Some(DOCUMENT.to_owned()),
            tenant: self.tenant.clone(),
            ..Default::default()
        };
        if let Some(filter) = filter {
            self.require(filter, &mut filters)?;
        }
        Ok(filters)
    }

    /// The store can ask for equal fields, all of them at once. Anything else is
    /// refused, never left out: a filter that is ignored shows too much.
    fn require(&self, filter: &Filter<Value>, to: &mut RecordFilters) -> Result<(), FilterError> {
        match filter {
            Filter::And(a, b) => {
                self.require(a, to)?;
                self.require(b, to)
            }
            Filter::Eq(field, value) if self.fields.contains(field) => {
                let wanted = MetadataFilter::Equals(value.clone());
                match to.metadata.insert(field.clone(), wanted.clone()) {
                    Some(before) if before != wanted => Err(FilterError::Must(
                        field.clone(),
                        "not be asked for with two values".into(),
                    )),
                    _ => Ok(()),
                }
            }
            Filter::Eq(field, _) => Err(FilterError::MissingField(field.clone())),
            Filter::Gt(..) | Filter::Lt(..) | Filter::Or(..) => {
                Err(FilterError::TypeError(format!("{filter:?}")))
            }
        }
    }

    /// The best documents and their similarity, best first, without any text.
    async fn best(
        &self,
        req: &VectorSearchRequest<Filter<Value>>,
    ) -> Result<Vec<(f64, String)>, VectorStoreError> {
        let filters = self.filters(req.filter())?;
        let asked = req.embed_f32(&self.model).await?;
        let store = self.store.read().await;
        // How many rows a document has isn't known here, so the store returns
        // every hit, without text or vectors, and the cut comes after.
        let hits = store
            .search_filtered_projected(
                &asked,
                Some(usize::MAX),
                Some(&filters),
                LifecycleQueryOptions::default(),
                ReadProjection::metadata_only(),
            )
            .await
            .map_err(failed)?;
        let metric = store.distance_metric();
        let mut seen = HashSet::new();
        Ok(hits
            .into_iter()
            .map(|hit| {
                let distance = f64::from(hit.distance);
                let score = match metric {
                    DistanceMetric::Cosine => 1.0 - distance,
                    _ => -distance,
                };
                let of = hit
                    .record
                    .relationships
                    .into_iter()
                    .find(|r| r.relation == PART_OF);
                (score, of.map_or(hit.record.id, |r| r.target_id))
            })
            .filter(|(score, _)| score.is_finite() && req.threshold().is_none_or(|t| *score >= t))
            .filter(|(_, id)| seen.insert(id.clone()))
            .take(usize::try_from(req.samples()).unwrap_or(usize::MAX))
            .collect())
    }
}

impl InsertDocuments for Documents {
    async fn insert_documents<Doc: Serialize + Embed + Send>(
        &self,
        documents: Vec<(Doc, Vec<Embedding>)>,
    ) -> Result<(), VectorStoreError> {
        let now = Utc::now();
        let mut rows = Vec::new();
        for (document, embeddings) in documents {
            let Some((whole, passages)) = embeddings.split_first() else {
                return Err(refused("a document without a vector is never found"));
            };
            let document = serde_json::to_value(&document)?;
            let fields: Map<String, Value> = self
                .fields
                .iter()
                .filter_map(|field| Some((field.clone(), document.get(field)?.clone())))
                .collect();
            let text = serde_json::to_string(&document)?;
            let mut first = row(DOCUMENT, &self.tenant, "document", now, JSON, text);
            first.metadata = (!fields.is_empty()).then_some(Value::Object(fields));
            for passage in passages {
                let text = passage.document.clone();
                let mut part = row(DOCUMENT, &self.tenant, "document", now, TEXT, text);
                part.metadata = first.metadata.clone();
                part.embedding = Some(numbers(passage));
                part.relationships.push(Relationship {
                    target_id: first.id.clone(),
                    relation: PART_OF.to_owned(),
                    weight: None,
                });
                rows.push(part);
            }
            first.embedding = Some(numbers(whole));
            rows.push(first);
        }
        Box::pin(self.store.read().await.add(&rows))
            .await
            .map_err(failed)?;
        Ok(())
    }
}

impl VectorStoreIndex for Documents {
    type Filter = Filter<Value>;

    async fn top_n<T: DeserializeOwned + Send>(
        &self,
        req: VectorSearchRequest<Self::Filter>,
    ) -> Result<Vec<VectorSearchResult<T>>, VectorStoreError> {
        let best = self.best(&req).await?;
        let store = self.store.read().await;
        let mut found = Vec::with_capacity(best.len());
        for (score, id) in best {
            // Text last, and only for what is shown.
            let Some(record) = Box::pin(store.get_by_id(&id)).await.map_err(failed)? else {
                continue;
            };
            let text = record.text_payload.ok_or_else(|| {
                refused(format!(
                    "the text of {id} is a lazy column; don't open it as one"
                ))
            })?;
            let document = serde_json::from_str(&text)?;
            found.push(VectorSearchResult::new(score, id, document));
        }
        Ok(found)
    }

    async fn top_n_ids(
        &self,
        req: VectorSearchRequest<Self::Filter>,
    ) -> Result<Vec<VectorSearchIdResult>, VectorStoreError> {
        let best = self.best(&req).await?;
        let hits = best.into_iter();
        Ok(hits
            .map(|(score, id)| VectorSearchIdResult::new(score, id))
            .collect())
    }
}

fn numbers(embedding: &Embedding) -> Vec<f32> {
    embedding.vec.iter().map(|x| *x as f32).collect()
}

fn refused(why: impl Into<String>) -> VectorStoreError {
    VectorStoreError::datastore(std::io::Error::other(why.into()))
}
