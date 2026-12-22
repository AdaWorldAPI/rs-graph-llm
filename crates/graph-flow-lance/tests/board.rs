//! A graph drives lance-graph's kanban loop: the graph asks, the board thinks,
//! seals and lands, the graph routes on the phase.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use causal_edge::edge::{CausalEdge64, InferenceType};
use causal_edge::pearl::CausalMask;
use causal_edge::plasticity::PlasticityState;
use graph_flow::{
    Context, ExecutionStatus, FlowRunner, GraphBuilder, InMemorySessionStorage, NextAction,
    Session, SessionStorage, Task, TaskResult,
};
use graph_flow_lance::board::{phase_in, Asks, EVIDENCE_KEY, MAILBOX_KEY, PHASE_KEY};
use graph_flow_lance::{board_handle, serve, BoardHandle, BoardTask, Evidence, Served};
use lance_graph_contract::alpha::AlphaAllocation;
use lance_graph_contract::canonical_node::{EdgeBlock, NodeGuid, NodeRow, TailVariant};
use lance_graph_contract::class_view::{ClassId, ClassView};
use lance_graph_contract::collapse_gate::MailboxId;
use lance_graph_contract::kanban::{ExecTarget, KanbanColumn as K, KanbanMove};
use lance_graph_contract::ontology::{DisplayTemplate, FieldRef};
use lance_graph_contract::revision::{CounterfactualVerdict, EvidentialEffect, RevisionVerdict};
use lance_graph_contract::scheduler::DatasetVersion;
use lance_graph_contract::soa_view::{MailboxSoaOwner, MailboxSoaView};
use lance_graph_dt64::dr::Extent;
use lance_graph_dt64::rubicon::{
    register_rubicon, route_on_revision, RubiconView, RUBICON_CLASS, RUBICON_FIELDS, RUBICON_REV,
};
use lance_graph_dt64::{BindStore, ClassSchema, MethodId, MethodRef};
use lance_graph_flow::cycle::{Board, Rows, Thinking, ThoughtCycle};
use lance_graph_planner::persist_sink::{
    CommitError, CommitOutcome, CycleId, DetachedCycleBatch, FrameMeta, LandedSlot, WalSink,
    WriteFailed,
};
use lance_graph_thought_git::spaces::reads::Checkout;
use lance_graph_thought_git::spaces::row_bytes;
use serde_json::{json, Value};

/// A class of this test, with one method per alternative.
const CLASS: u32 = 0x5117_0001;
const ROW: usize = 2;
const BYTE: usize = 200;

struct View(RubiconView);

impl ClassView for View {
    fn fields(&self, class: ClassId) -> &[FieldRef] {
        self.0.fields(class)
    }
    fn lens_fields(&self, lens: u32) -> Option<&[FieldRef]> {
        self.0
            .lens_fields(if lens == CLASS { RUBICON_CLASS } else { lens })
    }
    fn template(&self, _: ClassId) -> DisplayTemplate {
        DisplayTemplate::Detail
    }
    fn dolce_category_id(&self, _: ClassId) -> u8 {
        0
    }
}

fn store() -> &'static BindStore {
    let mut s = BindStore::new();
    register_rubicon(&mut s, &RubiconView::new()).unwrap();
    let methods = (0..2).map(|i| {
        let mut m = route_on_revision();
        m.id = MethodId(i);
        m.name = format!("alternative_{i}");
        m
    });
    let schema = ClassSchema {
        schema_rev: RUBICON_REV,
        field_count: RUBICON_FIELDS.len(),
        extent: Extent::DR64_CUBE,
    };
    s.register(&View(RubiconView::new()), CLASS, schema, methods.collect())
        .unwrap();
    Box::leak(Box::new(s))
}

fn rows() -> Vec<NodeRow> {
    (0..8u32)
        .map(|i| NodeRow {
            key: NodeGuid::mint_for(TailVariant::V3, 0x0C0C_0000, 1, 2, 3, 4, 0x22, i + 1),
            edges: EdgeBlock::default(),
            value: [i as u8; 480],
        })
        .collect()
}

fn w0(rows: Vec<NodeRow>) -> &'static AlphaAllocation<'static> {
    let rows: &'static [NodeRow] = Box::leak(rows.into_boxed_slice());
    Box::leak(Box::new(AlphaAllocation::over(rows)))
}

struct Owner(MailboxId, K);

impl MailboxSoaView for Owner {
    fn mailbox_id(&self) -> MailboxId {
        self.0
    }
    fn n_rows(&self) -> usize {
        0
    }
    fn w_slot(&self) -> u8 {
        0
    }
    fn current_cycle(&self) -> u32 {
        0
    }
    fn phase(&self) -> K {
        self.1
    }
    fn energy(&self) -> &[f32] {
        &[]
    }
    fn edges_raw(&self) -> &[u64] {
        &[]
    }
    fn meta_raw(&self) -> &[u32] {
        &[]
    }
    fn entity_type(&self) -> &[u16] {
        &[]
    }
}

impl MailboxSoaOwner for Owner {
    fn advance_phase(&mut self, to: K) -> KanbanMove {
        let from = std::mem::replace(&mut self.1, to);
        KanbanMove {
            mailbox: self.0,
            from,
            to,
            witness_chain_position: 0,
            exec: ExecTarget::Native,
        }
    }
}

/// The store: what is durable, and what goes wrong next.
#[derive(Default)]
struct Disk {
    rows: Vec<NodeRow>,
    head: u64,
    sealed: Vec<(CycleId, u64)>,
    /// The next commit publishes, but its acknowledgement is lost.
    lose_reply: bool,
    /// Each landing takes this long.
    slow: Duration,
}

#[derive(Clone)]
struct Wal(Arc<Mutex<Disk>>);

impl Wal {
    fn new() -> Self {
        Wal(Arc::new(Mutex::new(Disk {
            rows: rows(),
            ..Disk::default()
        })))
    }
    fn landings(&self) -> usize {
        self.0.lock().unwrap().sealed.len()
    }
    fn byte(&self, at: usize) -> u8 {
        row_bytes(&self.0.lock().unwrap().rows[ROW])[at]
    }
}

impl WalSink for Wal {
    async fn commit_cycle(
        &mut self,
        batch: DetachedCycleBatch,
    ) -> Result<CommitOutcome, CommitError> {
        let slow = self.0.lock().unwrap().slow;
        tokio::time::sleep(slow).await;
        let mut d = self.0.lock().unwrap();
        let (cycle, batch_hash) = (batch.frame.cycle, batch.batch_hash);
        let current_head = DatasetVersion(d.head);
        if d.sealed.contains(&(cycle, batch_hash)) {
            return Ok(CommitOutcome::Reconciled {
                current_head,
                cycle,
                batch_hash,
            });
        }
        if batch.frame.base_version != current_head {
            return Err(CommitError::Fenced { current_head });
        }
        for (row, bytes) in &batch.image {
            d.rows[*row as usize].value.copy_from_slice(&bytes[32..]);
        }
        d.head += 1;
        d.sealed.push((cycle, batch_hash));
        if std::mem::take(&mut d.lose_reply) {
            return Err(CommitError::Ambiguous {
                cycle,
                batch_hash,
                cause: "no answer".into(),
            });
        }
        Ok(CommitOutcome::Committed {
            version: DatasetVersion(d.head),
            cycle,
            batch_hash,
        })
    }
    async fn scan_sealed(&self, _: Option<CycleId>) -> Result<Vec<LandedSlot>, WriteFailed> {
        Ok(Vec::new())
    }
    async fn timeline(&self) -> Result<Vec<FrameMeta>, WriteFailed> {
        Ok(Vec::new())
    }
}

#[derive(Default)]
struct Count {
    thought: usize,
    learned: usize,
}

/// Each method predicts one byte; the evidence `{"saw": n}` is what happened.
struct Mind {
    byte: usize,
    guess: Vec<(MethodRef, u8)>,
    saw: Option<u8>,
    effect: EvidentialEffect,
    count: Arc<Mutex<Count>>,
}

impl Thinking for Mind {
    fn think(&mut self, m: &MethodRef, w0: &[NodeRow]) -> Option<Rows> {
        self.count.lock().unwrap().thought += 1;
        let (_, byte) = self.guess.iter().find(|(g, _)| g == m)?;
        let mut row = row_bytes(&w0[ROW]);
        row[self.byte] = *byte;
        Some(vec![(w0[ROW].key, row)])
    }

    fn observe(
        &mut self,
        _: &MethodRef,
        predicted: &Checkout<'_, '_>,
    ) -> Option<(CausalEdge64, RevisionVerdict)> {
        let said = predicted.read(rows()[ROW].key).ok()?[self.byte];
        if self.saw.is_some_and(|s| s != said) {
            return None;
        }
        let belief = CausalEdge64::pack(
            0,
            0,
            0,
            200,
            200,
            CausalMask::None,
            Default::default(),
            InferenceType::Deduction,
            PlasticityState::ALL_FROZEN,
            0,
        );
        let verdict = RevisionVerdict {
            effect: self.effect,
            counterfactual: CounterfactualVerdict::Necessary,
        };
        Some((belief, verdict))
    }
}

impl Evidence for Mind {
    fn learn(&mut self, evidence: &Value) -> Result<(), String> {
        let saw = evidence["saw"].as_u64().ok_or("expected {\"saw\": byte}")?;
        self.count.lock().unwrap().learned += 1;
        self.saw = Some(saw as u8);
        // What was seen is new; a verdict without it was not.
        self.effect = EvidentialEffect::IncreaseEligible;
        Ok(())
    }
}

type Fleet = std::collections::HashMap<MailboxId, Owner>;
type TestBoard = Board<'static, Wal, Fleet, Mind>;

struct Setup {
    board: TestBoard,
    wal: Wal,
    counts: Vec<Arc<Mutex<Count>>>,
}

/// One mailbox per entry: its id, the byte it thinks about, its two guesses.
fn setup(boxes: &[(MailboxId, usize, [u8; 2])]) -> Setup {
    let (store, wal, w0) = (store(), Wal::new(), w0(rows()));
    let fleet = boxes
        .iter()
        .map(|b| (b.0, Owner(b.0, K::Planning)))
        .collect();
    let mut board = Board::new(wal.clone(), fleet, DatasetVersion(0), CycleId(0), 0);
    let mut counts = Vec::new();
    for &(id, byte, guesses) in boxes {
        let guess: Vec<_> = guesses
            .iter()
            .enumerate()
            .map(|(i, &g)| (store.method_ref(CLASS, MethodId(i as _)).unwrap(), g))
            .collect();
        let methods = guess.iter().map(|g| g.0.clone()).collect();
        let count = Arc::<Mutex<Count>>::default();
        counts.push(count.clone());
        let mind = Mind {
            byte,
            guess,
            saw: None,
            effect: EvidentialEffect::IncreaseEligible,
            count,
        };
        board = board.with(ThoughtCycle::new(store, w0, id, methods).unwrap(), mind);
    }
    Setup { board, wal, counts }
}

/// The board's owner: serves, and moves the board when W0 moved. Returns how
/// often it moved.
async fn own(mut board: TestBoard, mut asks: Asks, wal: Wal) -> usize {
    let mut moved = 0;
    loop {
        match serve(&mut board, &mut asks).await {
            Served::Closed => return moved,
            Served::Moved(head) => {
                moved += 1;
                let rows = wal.0.lock().unwrap().rows.clone();
                board = board.onto(w0(rows), head).unwrap();
            }
        }
    }
}

struct Says(&'static str);

#[async_trait::async_trait]
impl Task for Says {
    fn id(&self) -> &str {
        self.0
    }
    async fn run(&self, _: Context) -> graph_flow::Result<TaskResult> {
        Ok(TaskResult::new(Some(self.0.into()), NextAction::End))
    }
}

struct Graphs {
    runner: FlowRunner,
    sessions: Arc<InMemorySessionStorage>,
}

/// think -> landed | dropped, by the phase.
fn graphs(board: &BoardHandle, timeout: Duration) -> Graphs {
    let mut graph = GraphBuilder::new("think")
        .add_task(BoardTask::new("think", board).into_task())
        .add_task(Arc::new(Says("landed")))
        .add_task(Arc::new(Says("dropped")))
        .add_conditional_edge(
            "think",
            |ctx| phase_in(ctx) == Some(K::Commit),
            "landed",
            "dropped",
        )
        .build();
    graph.set_task_timeout(timeout);
    let sessions = Arc::new(InMemorySessionStorage::new());
    let runner = FlowRunner::new(Arc::new(graph), sessions.clone());
    Graphs { runner, sessions }
}

const LONG: Duration = Duration::from_secs(20);

impl Graphs {
    async fn start(&self, session: &str, mailbox: MailboxId, evidence: Option<Value>) {
        let s = Session::new_from_task(session.into(), "think");
        s.context.set(MAILBOX_KEY, mailbox).await;
        if let Some(e) = evidence {
            s.context.set(EVIDENCE_KEY, e).await;
        }
        self.sessions.save(s).await.unwrap();
    }
    async fn saw(&self, session: &str, evidence: Value) {
        let s = self.sessions.get(session).await.unwrap().unwrap();
        s.context.set(EVIDENCE_KEY, evidence).await;
        self.sessions.save(s).await.unwrap();
    }
    /// The last answer, or `waiting`, or the error.
    async fn run(&self, session: &str) -> String {
        match self.runner.run(session).await {
            Err(e) => e.to_string(),
            Ok(r) => match r.status {
                ExecutionStatus::Completed => r.response.unwrap(),
                ExecutionStatus::WaitingForInput => "waiting".into(),
                other => panic!("{other:?}"),
            },
        }
    }
    async fn phase(&self, session: &str) -> Value {
        let s = self.sessions.get(session).await.unwrap().unwrap();
        s.context.get(PHASE_KEY).await.unwrap()
    }
}

/// FAILS IF: the graph does not carry a mailbox from `Planning` to its landing
/// or its veto in one run, or the edge does not see which.
#[tokio::test]
async fn a_graph_takes_a_mailbox_to_its_landing_or_its_veto() {
    for (saw, said, bytes) in [(60, "landed", 60), (99, "dropped", 2)] {
        let s = setup(&[(7, BYTE, [50, 60])]);
        let (handle, asks) = board_handle();
        let g = graphs(&handle, LONG);
        drop(handle);
        let ask = async {
            g.start("s", 7, Some(json!({ "saw": saw }))).await;
            assert_eq!(g.run("s").await, said);
            drop(g);
        };
        tokio::join!(own(s.board, asks, s.wal.clone()), ask);
        assert_eq!(s.wal.byte(BYTE), bytes);
    }
}

/// FAILS IF: an open question does not pause the graph, the session keeps more
/// than names and numbers, evidence is not what resumes it, is delivered twice
/// or stays in the session, or the thoughts are worked out again.
#[tokio::test]
async fn an_open_question_waits_for_evidence() {
    let s = setup(&[(7, BYTE, [50, 60])]);
    let (handle, asks) = board_handle();
    let g = graphs(&handle, LONG);
    drop(handle);
    let ask = async {
        g.start("s", 7, None).await;
        assert_eq!(g.run("s").await, "waiting");
        assert_eq!(g.run("s").await, "waiting", "nothing new was said");
        assert_eq!(
            g.phase("s").await,
            json!({"phase": "Evaluation", "head": 0})
        );
        let saved = g.sessions.get("s").await.unwrap().unwrap();
        let bytes = serde_json::to_string(&saved).unwrap().len();
        assert!(bytes < 512, "{bytes} bytes: no row, no thought");

        g.saw("s", json!("nonsense")).await;
        assert!(g.run("s").await.contains("expected"));
        g.saw("s", json!({"saw": 60})).await;
        assert_eq!(g.run("s").await, "landed");
        assert_eq!(g.phase("s").await, json!({"phase": "Commit", "head": 1}));
        let done = g.sessions.get("s").await.unwrap().unwrap();
        assert!(done.context.get::<Value>(EVIDENCE_KEY).await.is_none());
        drop(g);
    };
    tokio::join!(own(s.board, asks, s.wal.clone()), ask);
    let c = s.counts[0].lock().unwrap();
    assert_eq!((c.thought, c.learned), (2, 1));
}

/// FAILS IF: a mailbox whose evidence carries no landing deliberates in a
/// circle inside one task instead of asking for more.
#[tokio::test]
async fn planning_again_asks_the_graph_first() {
    let mut s = setup(&[(7, BYTE, [50, 60])]);
    let m = s.board.thinking_mut(7).unwrap();
    m.saw = Some(60);
    m.effect = EvidentialEffect::NoIncrease;
    let (handle, asks) = board_handle();
    let g = graphs(&handle, LONG);
    drop(handle);
    let ask = async {
        g.start("s", 7, None).await;
        let once = tokio::time::timeout(Duration::from_secs(5), g.run("s")).await;
        assert_eq!(once.expect("it must stop at Plan"), "waiting");
        assert_eq!(g.phase("s").await["phase"], "Plan");
        g.saw("s", json!({"saw": 60})).await;
        assert_eq!(g.run("s").await, "landed");
        drop(g);
    };
    tokio::join!(own(s.board, asks, s.wal.clone()), ask);
    assert_eq!(s.wal.landings(), 1);
}

/// FAILS IF: a graph that runs into its timeout during the seal takes the
/// attempt with it, or its next run lands a second time.
#[tokio::test]
async fn a_timed_out_task_does_not_cut_the_seal() {
    let s = setup(&[(7, BYTE, [50, 60])]);
    s.wal.0.lock().unwrap().slow = Duration::from_millis(100);
    let (handle, asks) = board_handle();
    let g = graphs(&handle, Duration::from_millis(30));
    let patient = graphs(&handle, LONG);
    drop(handle);
    let ask = async {
        g.start("s", 7, Some(json!({"saw": 60}))).await;
        assert!(g.run("s").await.contains("timed out"));
        patient.start("s", 7, None).await;
        assert_eq!(patient.run("s").await, "landed");
        drop((g, patient));
    };
    tokio::join!(own(s.board, asks, s.wal.clone()), ask);
    assert_eq!((s.wal.landings(), s.wal.byte(BYTE)), (1, 60));
}

/// FAILS IF: an ask whose task gave up before its turn still teaches the
/// mailbox, whose session will deliver the same evidence again.
#[tokio::test]
async fn an_ask_nobody_waits_for_is_skipped() {
    let s = setup(&[(7, BYTE, [50, 60])]);
    let (handle, asks) = board_handle();
    let g = graphs(&handle, Duration::from_millis(20));
    drop(handle);
    g.start("s", 7, Some(json!({"saw": 60}))).await;
    assert!(g.run("s").await.contains("timed out"), "nobody serves yet");
    let ask = async {
        assert_eq!(g.run("s").await, "landed", "the session kept it");
        drop(g);
    };
    tokio::join!(own(s.board, asks, s.wal.clone()), ask);
    assert_eq!(s.counts[0].lock().unwrap().learned, 1);
}

/// FAILS IF: a landing that waits for the other one's W0 loses its ask or its
/// evidence, reports "waiting" though it only yielded the row, or lands over
/// the other one's byte.
#[tokio::test]
async fn two_graphs_land_on_one_row_and_keep_both_bytes() {
    let s = setup(&[(7, BYTE, [50, 60]), (8, BYTE + 1, [70, 80])]);
    let (handle, asks) = board_handle();
    let g = graphs(&handle, LONG);
    drop(handle);
    let ask = async {
        g.start("a", 7, None).await;
        g.start("b", 8, None).await;
        assert_eq!(g.run("a").await, "waiting");
        // `b` learns while 7 can land too: both cast for the row in one step.
        g.saw("a", json!({"saw": 60})).await;
        g.saw("b", json!({"saw": 80})).await;
        let (a, b) = tokio::join!(g.run("a"), g.run("b"));
        assert_eq!((a.as_str(), b.as_str()), ("landed", "landed"));
        assert_eq!(g.phase("b").await["head"], 2);
        drop(g);
    };
    let (moved, ()) = tokio::join!(own(s.board, asks, s.wal.clone()), ask);
    assert_eq!(moved, 1);
    assert_eq!((s.wal.byte(BYTE), s.wal.byte(BYTE + 1)), (60, 80));
    assert_eq!(s.wal.landings(), 2);
    assert_eq!(s.counts[1].lock().unwrap().learned, 1);
}

/// FAILS IF: a mailbox that only yielded its row to another landing is
/// reported as waiting for evidence it already has.
#[tokio::test]
async fn a_yielded_row_is_not_an_open_question() {
    let mut s = setup(&[(7, BYTE, [50, 60]), (8, BYTE + 1, [70, 80])]);
    s.board.thinking_mut(7).unwrap().saw = Some(60);
    let (handle, asks) = board_handle();
    let g = graphs(&handle, LONG);
    drop(handle);
    let ask = async {
        g.start("b", 8, Some(json!({"saw": 80}))).await;
        assert_eq!(g.run("b").await, "landed");
        drop(g);
    };
    let (moved, ()) = tokio::join!(own(s.board, asks, s.wal.clone()), ask);
    assert_eq!(moved, 1);
    assert_eq!((s.wal.byte(BYTE), s.wal.byte(BYTE + 1)), (60, 80));
}

/// FAILS IF: an unknown outcome is reported as a landing, or running the
/// session again lands twice.
#[tokio::test]
async fn an_unknown_outcome_fails_the_run_and_the_next_one_settles_it() {
    let s = setup(&[(7, BYTE, [50, 60])]);
    s.wal.0.lock().unwrap().lose_reply = true;
    let (handle, asks) = board_handle();
    let g = graphs(&handle, LONG);
    drop(handle);
    let ask = async {
        g.start("s", 7, Some(json!({"saw": 60}))).await;
        assert!(g.run("s").await.contains("Ambiguous"));
        assert_eq!(g.run("s").await, "landed");
        drop(g);
    };
    tokio::join!(own(s.board, asks, s.wal.clone()), ask);
    assert_eq!(s.wal.landings(), 1);
}

/// FAILS IF: a session without a mailbox, with an unknown one, or without an
/// owner behind the handle hangs or passes.
#[tokio::test]
async fn a_task_without_a_mailbox_or_an_owner_fails() {
    let s = setup(&[(7, BYTE, [50, 60])]);
    let (handle, asks) = board_handle();
    let g = graphs(&handle, LONG);
    drop(handle);
    let bare = Session::new_from_task("bare".into(), "think");
    g.sessions.save(bare).await.unwrap();
    g.start("other", 9, None).await;
    let ask = async {
        assert!(g.run("bare").await.contains("no mailbox under"));
        assert!(g.run("other").await.contains("no mailbox 9"));
        drop(g);
    };
    tokio::join!(own(s.board, asks, s.wal.clone()), ask);

    let (handle, asks) = board_handle();
    drop(asks);
    let g = graphs(&handle, LONG);
    g.start("s", 7, None).await;
    assert!(g.run("s").await.contains("nobody serves the board"));
}
