use rig::{
    Embed, Model,
    completion::Message,
    driver::{Exchange, Local, Opened, Opening, Step, Transport},
    embeddings::{EmbedError, Embedding, EmbeddingResponse, TextEmbedder},
    error::ProviderError,
    operation,
    prelude::ModelExt,
    test_utils::{MockRuntime, MockScript, MockTurn},
    vector_store::{
        InsertDocuments, VectorSearchResult, VectorStoreError, VectorStoreIndex,
        request::{Filter, SearchFilter, VectorSearchRequest},
    },
    wire::Capabilities,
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

type Counting = Local<operation::Embedding>;

fn words() -> Model<Counting, Words> {
    let able = Capabilities::embedding(64, WORDS.len());
    Model::new(Local::new("words").with_capabilities(able), Words)
}

fn count(document: String) -> Embedding {
    let count = |word: &&str| document.split_whitespace().filter(|w| w == word).count();
    let vec = WORDS.iter().map(|word| count(word) as f64).collect();
    Embedding { document, vec }
}

impl Transport<Counting> for Words {
    fn send(&self, texts: Vec<String>, _: Exchange) -> Opening<Step<operation::Embedding>> {
        let answer = EmbeddingResponse::new(texts.into_iter().map(count).collect());
        let end = [Ok::<_, ProviderError>(Step::End(answer))];
        Opening::ready(Opened::new(futures::stream::iter(end)))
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

async fn documents(store: &Shared) -> Documents {
    let documents = Documents::new(store.clone(), words()).await.unwrap();
    documents.filter_by(["topic"]).unwrap()
}

async fn put(documents: &Documents, notes: Vec<Note>) {
    let mut rows = Vec::new();
    for note in notes {
        let passages = note.parts.iter().cloned().map(count).collect();
        rows.push((note, passages));
    }
    documents.insert_documents(rows).await.unwrap();
}

fn ask(query: &str, samples: u64) -> VectorSearchRequest {
    VectorSearchRequest::new(query, samples)
}

fn ask_where(query: &str, filter: Filter<Value>) -> VectorSearchRequest {
    ask(query, 10).with_filter(filter)
}

fn titles(found: &[VectorSearchResult<Note>]) -> Vec<&str> {
    found
        .iter()
        .map(|hit| hit.document.title.as_str())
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
    assert_eq!(found[0].document, notes()[2]);
    assert!(
        (found[0].score - (2.0_f64 / 3.0).sqrt()).abs() < 1e-5,
        "{}",
        found[0].score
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
    assert_eq!(ids[0].id, found[0].id);
    assert!((ids[0].score - 1.0).abs() < 1e-6, "{}", ids[0].score);
}

#[tokio::test]
async fn a_threshold_is_a_least_similarity() {
    let dir = tempfile::tempdir().unwrap();
    let documents = documents(&open(&dir, DistanceMetric::Cosine).await).await;
    put(&documents, notes()).await;
    let least = |threshold| documents.top_n::<Note>(ask("castle", 10).with_threshold(threshold));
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
    ada.append("talk", &[Message::user("mine")]).await.unwrap();
    assert!(jan.load("talk").await.unwrap().is_empty());
    jan.clear("talk").await.unwrap();
    assert_eq!(ada.load("talk").await.unwrap(), [Message::user("mine")]);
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
        talk.append("one", &messages).await.unwrap();
        said.extend(messages);
    }
    talk.append("two", &[Message::user("other")]).await.unwrap();

    drop(talk);
    let talk = Conversations::new(open(&dir, DistanceMetric::Cosine).await);
    assert_eq!(talk.load("one").await.unwrap(), said);

    talk.clear("one").await.unwrap();
    assert!(talk.load("one").await.unwrap().is_empty());
    assert_eq!(talk.load("two").await.unwrap(), [Message::user("other")]);
    talk.append("one", &[Message::user("again")]).await.unwrap();
    assert_eq!(talk.load("one").await.unwrap(), [Message::user("again")]);
}

/// Rig's own agent, which is told by the store what is known and what was said.
#[tokio::test]
async fn an_agent_gets_both_from_one_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, DistanceMetric::Dot).await;
    let documents = documents(&store).await;
    put(&documents, notes()).await;
    let talks = Conversations::new(store);
    let best = documents.top_n_ids(ask("rook", 1)).await.unwrap();
    assert_eq!(best[0].score, 2.0, "a dot product, higher is better");

    let turns = ["Lucena.", "By a bridge."].map(MockTurn::text);
    let model = Model::<MockScript, MockRuntime>::from_turns(turns);
    let agent = model.clone().instruct("Be brief.");
    let agent = agent.dynamic_context(1, documents).build();
    for asks in ["rook endgame", "coffee"] {
        let talk = talks.load("talk").await.unwrap();
        let answer = agent.prompt(asks).history(talk).await.unwrap();
        talks.append("talk", &answer.messages).await.unwrap();
    }

    let asked = model.requests();
    let first = format!("{:?}", asked[0]);
    assert!(first.contains("Lucena") && !first.contains("Espresso"));
    let second = format!("{:?}", asked[1]);
    assert!(second.contains("rook endgame") && second.contains("Espresso"));
    assert_eq!(talks.load("talk").await.unwrap().len(), 4);
}

/// Something else in the same store, put there by somebody else.
#[tokio::test]
async fn only_documents_are_found() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir, DistanceMetric::Cosine).await;
    let documents = documents(&store).await;
    put(&documents, notes()).await;
    let mut other = {
        let store = store.read().await;
        store.list(Some(1), None).await.unwrap().remove(0)
    };
    other.id = rig_lance_context::store::generate_id();
    other.source = Some("somebody".into());
    other.relationships.clear();
    other.embedding = Some(vec![0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
    store.read().await.add(&[other.clone()]).await.unwrap();

    let ids = documents.top_n_ids(ask("castle", 10)).await.unwrap();
    assert_eq!(ids.len(), 3);
    assert!(ids.iter().all(|hit| hit.id != other.id));
}

#[tokio::test]
async fn a_document_without_a_vector_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let documents = documents(&open(&dir, DistanceMetric::Cosine).await).await;
    let row = (notes().remove(0), Vec::new());
    assert!(documents.insert_documents(vec![row]).await.is_err());
}

#[tokio::test]
async fn a_store_that_does_not_fit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        Documents::new(open(&dir, DistanceMetric::L2).await, words())
            .await
            .is_err()
    );
}
