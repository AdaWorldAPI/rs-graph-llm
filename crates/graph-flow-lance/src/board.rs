//! graph-flow over lance-graph's kanban loop.
//!
//! The loop is `lance_graph_flow::cycle::Board`. It owns the phases, the
//! thoughts and the seal, and it runs without this crate. Here a graph only
//! asks it to go on with one mailbox and routes on the phase that comes back.
//!
//! A task cannot hold the board. The board borrows its W0 and its methods, and
//! graph-flow drops a task that runs into the graph's timeout, which in the
//! middle of a seal would lose the attempt. So the board stays with its owner,
//! who runs [`serve`], and a [`BoardTask`] sends it an ask and waits. A task
//! that is dropped takes nothing with it: the owner finishes, and the next run
//! of the session finds the result.
//!
//! | the mailbox | the task |
//! |---|---|
//! | entered `Commit` or `Prune` | goes on (`ContinueAndExecute` unless [`BoardTask::with_next`]) |
//! | rests in `Evaluation`: nothing decides between its thoughts | `WaitForInput` |
//! | entered `Plan`: the evidence so far does not carry a landing | `WaitForInput` |
//!
//! What resumes a waiting session is the value under [`EVIDENCE_KEY`]. It goes
//! to the mailbox's [`Evidence`], which may confirm or refute a thought. It
//! never sets a phase.
//!
//! The `Context` holds the mailbox, the evidence and `{"phase","head"}`, never
//! a row or a thought.

use std::sync::Arc;

use async_trait::async_trait;
use graph_flow::{Context, GraphError, NextAction, Result, Task, TaskResult};
use lance_graph_contract::collapse_gate::MailboxId;
use lance_graph_contract::kanban::KanbanColumn;
use lance_graph_contract::scheduler::DatasetVersion;
use lance_graph_flow::cycle::{Board, StepError, Thinking};
use lance_graph_planner::persist_sink::{CommitError, PersistError, WalSink};
use lance_graph_supervisor::cycle_driver::{CycleError, MailboxFleet};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

/// The `Context` key that names the session's mailbox.
pub const MAILBOX_KEY: &str = "board.mailbox";

/// The `Context` key new evidence arrives under.
pub const EVIDENCE_KEY: &str = "board.evidence";

/// The `Context` key the task writes `{"phase","head"}` to.
pub const PHASE_KEY: &str = "board.phase";

/// Asks that may wait while the owner is busy; further tasks wait to send.
const QUEUE: usize = 64;

/// A mailbox's thinking that can be told what happened.
pub trait Evidence: Thinking {
    /// Take in what a graph learned, for the next `observe`. The same value
    /// may arrive twice, after a timeout for example, and must count once.
    ///
    /// # Errors
    /// The value is not evidence this thinking understands.
    fn learn(&mut self, evidence: &Value) -> std::result::Result<(), String>;
}

/// Where an asked mailbox stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    /// Its phase.
    pub phase: KanbanColumn,
    /// The version of the last landing on the board, whichever mailbox's.
    pub head: DatasetVersion,
}

struct Ask {
    mailbox: MailboxId,
    evidence: Option<Value>,
    reply: oneshot::Sender<std::result::Result<Stop, String>>,
}

/// The graphs' end: asks the board's owner.
#[derive(Clone)]
pub struct BoardHandle(mpsc::Sender<Ask>);

/// The owner's end, for [`serve`].
pub struct Asks {
    queue: mpsc::Receiver<Ask>,
    /// The ask a moved W0 interrupted. It goes on first.
    open: Option<Ask>,
}

/// One board's two ends.
#[must_use]
pub fn board_handle() -> (BoardHandle, Asks) {
    let (tx, queue) = mpsc::channel(QUEUE);
    (BoardHandle(tx), Asks { queue, open: None })
}

/// Why [`serve`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    /// A landing was fenced: W0 is at this version now. Take the board
    /// `onto` it and serve again. The ask in progress is kept.
    Moved(DatasetVersion),
    /// Every handle is gone.
    Closed,
}

/// Answer asks with `board` until W0 moves or every handle is gone.
///
/// Run it where the board lives, and to its end: like `Board::step`, it must
/// not be dropped during a seal.
pub async fn serve<S, F, T>(board: &mut Board<'_, S, F, T>, asks: &mut Asks) -> Served
where
    S: WalSink,
    F: MailboxFleet,
    T: Evidence,
{
    loop {
        let mut ask = match asks.open.take() {
            Some(open) => open,
            None => match asks.queue.recv().await {
                // Dropped before its turn: the session still has the evidence.
                Some(ask) if ask.reply.is_closed() => continue,
                Some(ask) => ask,
                None => return Served::Closed,
            },
        };
        let answer = match go_on(board, &mut ask).await {
            Ok(stop) => Ok(stop),
            Err(Halt::Moved(head)) => {
                asks.open = Some(ask);
                return Served::Moved(head);
            }
            Err(Halt::Failed(why)) => Err(why),
        };
        // A task that no longer waits reads the phase on its next run.
        let _ = ask.reply.send(answer);
    }
}

enum Halt {
    Moved(DatasetVersion),
    Failed(String),
}

/// Step the board until the asked mailbox is done, needs evidence, or cannot
/// move. The other mailboxes move along with it, as in every step.
async fn go_on<S, F, T>(
    board: &mut Board<'_, S, F, T>,
    ask: &mut Ask,
) -> std::result::Result<Stop, Halt>
where
    S: WalSink,
    F: MailboxFleet,
    T: Evidence,
{
    let id = ask.mailbox;
    let phase = |board: &Board<'_, S, F, T>| board.mind(id).map(|m| m.at().to);
    let Some(mut at) = phase(board) else {
        return Err(Halt::Failed(format!("the board has no mailbox {id}")));
    };
    // Taken, so that an ask kept across a moved W0 delivers it once.
    if let Some(evidence) = ask.evidence.take() {
        if let Some(thinking) = board.thinking_mut(id) {
            thinking.learn(&evidence).map_err(Halt::Failed)?;
        }
    }
    while !at.is_absorbing() {
        let before = board.head();
        let moves = board.step().await.map_err(halt)?;
        let moved = moves.iter().find(|m| m.mailbox == id).map(|m| m.to);
        match moved {
            Some(to) => {
                at = to;
                if to == KanbanColumn::Plan {
                    break;
                }
            }
            // It rests, unless another mailbox landed: then it may only have
            // yielded a row to that one, and the next step tells.
            None if board.head() == before => break,
            None => {}
        }
    }
    Ok(Stop {
        phase: at,
        head: board.head(),
    })
}

fn halt(e: StepError) -> Halt {
    if let StepError::Cycle(CycleError::Seal(f)) = &e {
        if let PersistError::Commit(CommitError::Fenced { current_head }) = f.cause {
            return Halt::Moved(current_head);
        }
    }
    Halt::Failed(format!("the board stopped: {e:?}"))
}

/// Goes on with the session's mailbox until it is done or needs evidence.
pub struct BoardTask {
    id: String,
    board: BoardHandle,
    next: NextAction,
}

impl BoardTask {
    /// A task over the board behind `board`. The mailbox comes from the
    /// session, under [`MAILBOX_KEY`], so one graph serves every mailbox.
    pub fn new(id: impl Into<String>, board: &BoardHandle) -> Self {
        Self {
            id: id.into(),
            board: board.clone(),
            next: NextAction::ContinueAndExecute,
        }
    }

    /// Return `next` instead of `NextAction::ContinueAndExecute` once the
    /// mailbox is done.
    pub fn with_next(mut self, next: NextAction) -> Self {
        self.next = next;
        self
    }

    /// Finish building.
    pub fn into_task(self) -> Arc<dyn Task> {
        Arc::new(self)
    }
}

/// The phase a [`BoardTask`] left in `ctx`, for a conditional edge.
#[must_use]
pub fn phase_in(ctx: &Context) -> Option<KanbanColumn> {
    let v: Value = ctx.get_sync(PHASE_KEY)?;
    PHASES
        .into_iter()
        .find(|p| v["phase"] == format!("{p:?}").as_str())
}

const PHASES: [KanbanColumn; 6] = [
    KanbanColumn::Planning,
    KanbanColumn::CognitiveWork,
    KanbanColumn::Evaluation,
    KanbanColumn::Commit,
    KanbanColumn::Plan,
    KanbanColumn::Prune,
];

#[async_trait]
impl Task for BoardTask {
    fn id(&self) -> &str {
        &self.id
    }

    async fn run(&self, context: Context) -> Result<TaskResult> {
        let gone = || GraphError::TaskExecutionFailed("nobody serves the board".into());
        let mailbox: MailboxId = context
            .get(MAILBOX_KEY)
            .await
            .ok_or_else(|| GraphError::ContextError(format!("no mailbox under '{MAILBOX_KEY}'")))?;
        let (reply, answer) = oneshot::channel();
        let ask = Ask {
            mailbox,
            evidence: context.get(EVIDENCE_KEY).await,
            reply,
        };
        self.board.0.send(ask).await.map_err(|_| gone())?;
        let answer = answer.await.map_err(|_| gone())?;
        // Only an answer proves that the evidence arrived.
        context.remove(EVIDENCE_KEY).await;
        let Stop { phase, head } = answer.map_err(GraphError::TaskExecutionFailed)?;
        let name = format!("{phase:?}");
        context
            .set(PHASE_KEY, json!({ "phase": name, "head": head.0 }))
            .await;
        let next = if phase.is_absorbing() {
            self.next.clone()
        } else {
            NextAction::WaitForInput
        };
        let status = format!("mailbox {mailbox} is in {name}");
        Ok(TaskResult::new_with_status(None, next, Some(status)))
    }
}
