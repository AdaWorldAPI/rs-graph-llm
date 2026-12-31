use std::sync::Arc;

use rig::{
    Embed, OneOrMany,
    completion::Message,
    embeddings::{EmbedError, Embedding, EmbeddingError, EmbeddingModel, TextEmbedder},
    memory::ConversationMemory,
    vector_store::{
        InsertDocuments, VectorStoreError, VectorStoreIndex,
        request::{Filter, SearchFilter, VectorSearchRequest},
    },
};
use rig_lance_context::{
    Conversations, Documents, Shared, share,
    store::{ContextStore, ContextStoreOptions, DistanceMetric},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Counts words from a fixed list: enough to tell what a text is about.
#[derive(Clone)]
struct Words;

const WORDS: [&str; 6] = ["rook", "endgame", "castle", "coffee", "beans", "roast"];

impl EmbeddingModel for Words {
    const MAX_DOCUMENTS: usize = 64;
    type Client = ();

    fn make(_: &(), _: impl Into<String>, _: Option<usize>) -> Self {
        Self
    }

    fn ndims(&self) -> usize {
        WORDS.len()
    }

    async fn embed_texts(
        &self,
        texts: impl IntoIterator<Item = String> + Send,
    ) -> Result<Vec<Embedding>, EmbeddingError> {
        Ok(texts
            .into_iter()
            .map(|document| {
                let count = |word: &&str| document.split_whitespace().filter(|w| w == word).count();
                let vec = WORDS.iter().map(|word| count(word) as f64).collect();
                Embedding { document, vec }
            })
            .collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Note {
    title: String,
    topic: String,
    parts: Vec<String>,
}

impl Embed for Note {
    fn embed(&self, embedder: &mut TextEmbedder) -> Result<(), EmbedError> {
        self.parts.iter().for_each(|p| embedder.embed(p.clone()));
        Ok(())
    }
}

fn note(title: &str, topic: &str, parts: &[&str]) -> Note {
    Note {
        title: title.into(),
        topic: topic.into(),
        parts: parts.iter().map(|p| (*p).into()).collect(),
    }
}

fn notes() -> Vec<Note> {
    vec![
        note(
            "Lucena",
            "chess",
            &["rook endgame", "castle rook", "rook rook endgame"],
        ),
        note("Castling", "chess", &["castle"]),
        note("Espresso", "kitchen", &["coffee beans roast"]),
    ]
}

async fn open(dir: &tempfile::TempDir, metric: DistanceMetric) -> Shared {
    let options = ContextStoreOptions {
        embedding_dim: Some(WORDS.len() as i32),
        distance_metric: Some(metric),
        ..Default::default()
    };
    let uri = dir.path().join("context.lance");
    let store = ContextStore::open_with_options(uri.to_str().unwrap(), options);
    share(store.await.unwrap())
}

async fn documents(store: &Shared) -> Documents<Words> {
    let documents = Documents::new(store.clone(), Words).await.unwrap();
    documents.filter_by(["topic"]).unwrap()
}

async fn put(documents: &Documents<Words>, notes: Vec<Note>) {
    let mut rows = Vec::new();
    for note in notes {
        let passages = Words.embed_texts(note.parts.clone()).await.unwrap();
        rows.push((note, OneOrMany::many(passages).unwrap()));
    }
    documents.insert_documents(rows).await.unwrap();
}

fn ask(query: &str, samples: u64) -> VectorSearchRequest<Filter<Value>> {
    VectorSearchRequest::builder()
        .query(query)
        .samples(samples)
        .build()
}

fn ask_where(query: &str, filter: Filter<Value>) -> VectorSearchRequest<Filter<Value>> {
    let ask = VectorSearchRequest::builder().query(query).samples(10);
    ask.filter(filter).build()
}

fn titles(found: &[(f64, String, Note)]) -> Vec<&str> {
    found
        .iter()
        .map(|(_, _, note)| note.title.as_str())
        .collect()
}

#[tokio::test]
async fn a_document_comes_back_whole_and_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    put(
        &documents(&open(&dir, DistanceMetric::Cosine).await).await,
        notes(),
    )
    .await;

    let documents = documents(&open(&dir, DistanceMetric::Cosine).await).await;
    let found = documents
        .top_n::<Note>(ask("coffee roast", 1))
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].2, notes()[2]);
    assert!(
        (found[0].0 - (2.0_f64 / 3.0).sqrt()).abs() < 1e-5,
        "{}",
        found[0].0
    );
}

#[tokio::test]
async fn a_document_with_many_passages_is_found_through_any_and_shown_once() {
    let dir = tempfile::tempdir().unwrap();
    let documents = documents(&open(&dir, DistanceMetric::Cosine).await).await;
    put(&documents, notes()).await;

    // All three passages of the first note are closer than the second note is.
    let found = documents
        .top_n::<Note>(ask("rook endgame castle", 2))
        .await
        .unwrap();
    assert_eq!(titles(&found), ["Lucena", "Castling"]);
    // Its second passage is the best match here, and the id is the document's.
    let ids = documents.top_n_ids(ask("castle rook", 1)).await.unwrap();
    assert_eq!(ids[0].1, found[0].1);
    assert!((ids[0].0 - 1.0).abs() < 1e-6, "{}", ids[0].0);
}

#[tokio::test]
async fn a_threshold_is_a_least_similarity() {
    let dir = tempfile::tempdir().unwrap();
    let documents = documents(&open(&dir, DistanceMetric::Cosine).await).await;
    put(&documents, notes()).await;
    let least = |threshold| {
        let ask = VectorSearchRequest::builder().query("castle").samples(10);
        documents.top_n::<Note>(ask.threshold(threshold).build())
    };
    assert_eq!(titles(&least(0.9).await.unwrap()), ["Castling"]);
    assert_eq!(titles(&least(0.5).await.unwrap()), ["Castling", "Lucena"]);
}

#[tokio::test]
async fn a_filter_narrows_and_one_that_cannot_be_asked_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let documents = documents(&open(&dir, DistanceMetric::Cosine).await).await;
    put(&documents, notes()).await;
    type F = Filter<Value>;

    let kitchen = ask_where("rook", F::eq("topic", json!("kitchen")));
    let found = documents.top_n::<Note>(kitchen).await.unwrap();
    assert_eq!(titles(&found), ["Espresso"]);

    let chess = || F::eq("topic", json!("chess"));
    for filter in [
        F::eq("title", json!("Lucena")),
        chess().or(F::eq("topic", json!("kitchen"))),
        F::gt("topic", json!("a")),
        chess().and(F::eq("topic", json!("kitchen"))),
    ] {
        let refused = documents.top_n_ids(ask_where("rook", filter.clone())).await;
        assert!(
            matches!(refused, Err(VectorStoreError::FilterError(_))),
            "{filter:?}"
        );
    }
}

#[tokio::test]
async fn a_tenant_finds_and_remembers_only_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, DistanceMetric::Cosine).await;
    let ada = documents(&store).await.tenant("ada");
    let jan = documents(&store).await.tenant("jan");
    put(&ada, vec![notes().remove(0)]).await;
    put(&jan, vec![notes().remove(1)]).await;
    let found = ada.top_n::<Note>(ask("castle", 10)).await.unwrap();
    assert_eq!(titles(&found), ["Lucena"]);
    // A field named like the column would let a row name its own tenant.
    assert!(ada.filter_by(["tenant"]).is_err());

    let (ada, jan) = (
        Conversations::new(store.clone()).tenant("ada"),
        Conversations::new(store).tenant("jan"),
    );
    ada.append("talk", vec![Message::user("mine")])
        .await
        .unwrap();
    assert!(jan.load("talk").await.unwrap().is_empty());
    jan.clear("talk").await.unwrap();
    assert_eq!(
        written(&ada.load("talk").await.unwrap()),
        written(&[Message::user("mine")])
    );
}

#[tokio::test]
async fn a_conversation_keeps_its_order_and_only_it_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let talk = Conversations::new(open(&dir, DistanceMetric::Cosine).await);
    let mut said = Vec::new();
    for turn in 0..3 {
        let messages: Vec<_> = (0..8)
            .map(|n| match n % 2 {
                0 => Message::user(format!("{turn}.{n}")),
                _ => Message::assistant(format!("{turn}.{n}")),
            })
            .collect();
        said.extend(messages.clone());
        talk.append("one", messages).await.unwrap();
    }
    talk.append("two", vec![Message::user("other")])
        .await
        .unwrap();

    drop(talk);
    let talk = Conversations::new(open(&dir, DistanceMetric::Cosine).await);
    assert_eq!(written(&talk.load("one").await.unwrap()), written(&said));

    talk.clear("one").await.unwrap();
    assert!(talk.load("one").await.unwrap().is_empty());
    assert_eq!(
        written(&talk.load("two").await.unwrap()),
        written(&[Message::user("other")])
    );
    talk.append("one", vec![Message::user("again")])
        .await
        .unwrap();
    assert_eq!(
        written(&talk.load("one").await.unwrap()),
        written(&[Message::user("again")])
    );
}

/// What is in the store of messages. Rig 0.39 reads a text's missing extras back as
/// empty ones, so its own comparison takes a message for another after one trip.
fn written(messages: &[Message]) -> Value {
    serde_json::to_value(messages).unwrap()
}

/// One store for both, behind the two types an agent holds.
#[tokio::test]
async fn an_agent_gets_both_from_one_store() {
    use rig::vector_store::VectorStoreIndexDyn;
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, DistanceMetric::Dot).await;
    let documents = documents(&store).await;
    put(&documents, notes()).await;
    let memory: Arc<dyn ConversationMemory> = Arc::new(Conversations::new(store));
    memory
        .append("talk", vec![Message::user("rook")])
        .await
        .unwrap();

    let index: Box<dyn VectorStoreIndexDyn> = Box::new(documents);
    let found = VectorStoreIndexDyn::top_n(&*index, ask("rook", 10))
        .await
        .unwrap();
    assert_eq!(found.len(), 3, "what was said is not a document");
    assert_eq!(found[0].2["title"], "Lucena");
    assert_eq!(found[0].0, 2.0, "a dot product, higher is better");
}

#[tokio::test]
async fn a_store_that_does_not_fit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Documents::new(open(&dir, DistanceMetric::L2).await, Words)
            .await
            .is_err()
    );
}
