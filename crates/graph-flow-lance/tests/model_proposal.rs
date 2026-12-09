//! A model proposal can select one checked native continuation, and a refused
//! proposal cannot. The model sees only the materialized export; z8run and
//! graph-flow continue to exchange handles, never rows.

use std::sync::Arc;

use async_trait::async_trait;
use graph_flow::{Context, Graph, GraphBuilder, MessageRole, NextAction, Task, TaskResult};
use graph_flow_lance::z8run::factory as graph_flow_factory;
use graph_flow_lance::{
    Completion, Envelope, GraphFlowHost, LanceRegistry, LanceTask, LlmTask, RegistryStats,
    DEFAULT_KEY,
};
use lance_graph_report::boundary::Catalog;
use lance_graph_report::{
    AbiBatch, CellValue, Column, FieldId, LaneData, Measure, PlannerPolicy, SourceId,
};
use serde_json::{json, Value};
use uuid::Uuid;
use z8run_core::engine::NodeExecutorFactory;
use z8run_core::FlowMessage;
use z8run_lance::nodes::factory as lance_factory;

const A: FieldId = FieldId(1);
const V: FieldId = FieldId(2);

struct Raw {
    a: Vec<u32>,
    v: Vec<i32>,
}

fn fixture(n: usize, seed: u64) -> (Arc<LanceRegistry>, Raw) {
    let reg = Arc::new(LanceRegistry::new(PlannerPolicy::default()));
    let mut s = seed;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let labels = ["a0", "a1", "a2", "a3"];
    let a_raw: Vec<String> = (0..n)
        .map(|_| labels[(next() % 4) as usize].to_string())
        .collect();
    let v: Vec<i32> = (0..n).map(|_| (next() % 100) as i32).collect();
    let (a, da) = {
        let mut cam = reg.cam.write().unwrap();
        let mut kv = reg.kv.write().unwrap();
        let a = cam.canonicalize(A, a_raw.iter().map(String::as_str), &mut kv);
        (a, cam.domain(A))
    };
    *reg.catalog.write().unwrap() = Catalog::default().with("a", A).with("v", V);
    let raw = Raw {
        a: a.to_vec(),
        v: v.clone(),
    };
    let batch = AbiBatch::new(SourceId(5), 1, n)
        .with_column(Column::coordinate(A, a, da))
        .unwrap()
        .with_column(Column::value(V, LaneData::I32(v.into())))
        .unwrap();
    reg.publish("osint", batch).unwrap();
    (reg, raw)
}

fn start() -> FlowMessage {
    FlowMessage::new(Uuid::now_v7(), "trigger", json!({}), Uuid::now_v7())
}

async fn lance(
    reg: &Arc<LanceRegistry>,
    node: &'static str,
    cfg: Value,
    msg: FlowMessage,
) -> FlowMessage {
    let n = lance_factory(node, reg).create(cfg).await.unwrap();
    let mut out = n.process(msg).await.unwrap();
    assert_eq!(out.len(), 1);
    out.pop().unwrap()
}

async fn graph_flow(
    host: &Arc<GraphFlowHost>,
    cfg: Value,
    msg: FlowMessage,
) -> z8run_core::Z8Result<FlowMessage> {
    let n = graph_flow_factory(host).create(cfg).await?;
    let mut out = n.process(msg).await?;
    assert_eq!(out.len(), 1);
    Ok(out.pop().unwrap())
}

/// source, `v >= 10`, rows by `a`, count and sum: built by z8run nodes.
async fn z8run_plan(reg: &Arc<LanceRegistry>) -> FlowMessage {
    let mut msg = lance(reg, "lance-source", json!({"source": "osint"}), start()).await;
    for (node, cfg) in [
        (
            "lance-filter",
            json!({"field": "v", "op": "ge", "value": 10}),
        ),
        ("lance-axis", json!({"coord": "a", "role": "row"})),
        ("lance-measure", json!({"op": "count"})),
        ("lance-measure", json!({"op": "sum", "field": "v"})),
    ] {
        msg = lance(reg, node, cfg, msg).await;
    }
    assert_eq!(msg.payload["$kind"], "lance-abi");
    assert_eq!(msg.payload["role"], "plan");
    assert!(msg.payload.to_string().len() < 200, "{}", msg.payload);
    msg
}

fn int(c: CellValue) -> i64 {
    match c {
        CellValue::Int(i) => i,
        other => panic!("expected an integer cell, got {other:?}"),
    }
}

/// Keeps the incoming plan beside the working key, so the model can inspect an
/// export of the baseline while its proposal continues from the same plan.
struct KeepPlan;

#[async_trait]
impl Task for KeepPlan {
    fn id(&self) -> &str {
        "keep-plan"
    }

    async fn run(&self, ctx: Context) -> graph_flow::Result<TaskResult> {
        let plan: Value = ctx
            .get(DEFAULT_KEY)
            .await
            .expect("the incoming z8run plan");
        assert_eq!(plan["role"], "plan");
        ctx.set("plan.base", plan).await;
        Ok(TaskResult::new(None, NextAction::ContinueAndExecute))
    }
}

/// Deterministic model double: it proposes one structured follow-up operation.
struct ProposalDouble;

#[async_trait]
impl Completion for ProposalDouble {
    async fn complete(&self, prompt: String) -> graph_flow::Result<String> {
        assert!(prompt.contains("\"pages\""), "model saw an export");
        assert!(!prompt.contains("lance-abi"), "model saw no handle");
        Ok(json!({
            "operation": "tighten_threshold",
            "field": "v",
            "op": "ge",
            "value": 50
        })
        .to_string())
    }
}

/// A structured proposal that must not select any native continuation.
struct RefusedProposalDouble;

#[async_trait]
impl Completion for RefusedProposalDouble {
    async fn complete(&self, _prompt: String) -> graph_flow::Result<String> {
        Ok(json!({
            "operation": "tighten_threshold",
            "field": "v",
            "op": "ge",
            "value": 75
        })
        .to_string())
    }
}

/// Verifies the model proposal and routes to the one existing Lance task it
/// selected. The model answer itself never becomes substrate state.
struct ApplyProposal;

#[async_trait]
impl Task for ApplyProposal {
    fn id(&self) -> &str {
        "apply-proposal"
    }

    async fn run(&self, ctx: Context) -> graph_flow::Result<TaskResult> {
        let history = ctx.get_chat_history().await;
        let answer = history
            .last_messages(1)
            .first()
            .expect("the model answered");
        assert_eq!(answer.role, MessageRole::Assistant);
        let proposal: Value = serde_json::from_str(&answer.content).map_err(|e| {
            graph_flow::GraphError::TaskExecutionFailed(format!(
                "model proposal is not JSON: {e}"
            ))
        })?;
        let expected = json!({
            "operation": "tighten_threshold",
            "field": "v",
            "op": "ge",
            "value": 50
        });
        if proposal != expected {
            return Err(graph_flow::GraphError::TaskExecutionFailed(format!(
                "unsupported model proposal: {proposal}"
            )));
        }
        Ok(TaskResult::new(
            None,
            NextAction::GoTo("tighten".to_string()),
        ))
    }
}

/// Copies the follow-up result handle back to the seam's output key.
struct EmitFollowup;

#[async_trait]
impl Task for EmitFollowup {
    fn id(&self) -> &str {
        "emit-followup"
    }

    async fn run(&self, ctx: Context) -> graph_flow::Result<TaskResult> {
        let result: Value = ctx
            .get("plan.base")
            .await
            .expect("the follow-up result");
        assert_eq!(result["role"], "result");
        ctx.set(DEFAULT_KEY, result).await;
        Ok(TaskResult::new(None, NextAction::End))
    }
}

fn proposal_graph(reg: &Arc<LanceRegistry>, model: Arc<dyn Completion>) -> Arc<Graph> {
    let mut b = GraphBuilder::new("proposal");
    let tasks: Vec<Arc<dyn Task>> = vec![
        Arc::new(KeepPlan),
        LanceTask::execute("baseline-execute", reg).into_task(),
        LanceTask::materialize("baseline-materialize", reg).into_task(),
        LlmTask::new("propose", model, "Choose the checked follow-up filter.")
            .with_next(NextAction::ContinueAndExecute)
            .into_task(),
        Arc::new(ApplyProposal),
        LanceTask::filter(
            "tighten",
            reg,
            lance_graph_report::Selection::cmp(
                V,
                lance_graph_report::CmpOp::Ge,
                lance_graph_report::Scalar::Int(50),
            ),
        )
        .with_key("plan.base")
        .into_task(),
        LanceTask::execute("followup-execute", reg)
            .with_key("plan.base")
            .into_task(),
        Arc::new(EmitFollowup),
    ];
    for task in tasks {
        b = b.add_task(task);
    }
    for (from, to) in [
        ("keep-plan", "baseline-execute"),
        ("baseline-execute", "baseline-materialize"),
        ("baseline-materialize", "propose"),
        ("propose", "apply-proposal"),
        ("tighten", "followup-execute"),
        ("followup-execute", "emit-followup"),
    ] {
        b = b.add_edge(from.to_string(), to.to_string());
    }
    Arc::new(b.set_start_task("keep-plan".to_string()).build())
}

#[tokio::test]
async fn a_checked_model_proposal_selects_a_followup_native_operation() {
    let (reg, raw) = fixture(20_000, 7);
    let graph = proposal_graph(&reg, Arc::new(ProposalDouble));
    let host = Arc::new(GraphFlowHost::in_memory().with_graph("proposal", graph));

    let out = graph_flow(&host, json!({"graph": "proposal"}), z8run_plan(&reg).await)
        .await
        .unwrap();
    assert_eq!(out.payload["role"], "result");
    let followup = reg
        .result(&Envelope::from_json(&out.payload).unwrap())
        .unwrap();
    let ms = followup.measures().to_vec();
    for key in followup.row_keys() {
        let (mut count, mut sum) = (0i64, 0i64);
        for row in 0..raw.v.len() {
            if raw.a[row] == key[0] && raw.v[row] >= 50 {
                count += 1;
                sum += i64::from(raw.v[row]);
            }
        }
        assert_eq!(int(followup.value(&ms[0], &[], &key, &[])), count);
        assert_eq!(int(followup.value(&ms[1], &[], &key, &[])), sum);
    }

    let baseline_count = raw.v.iter().filter(|&&v| v >= 10).count() as i64;
    let followup_count = raw.v.iter().filter(|&&v| v >= 50).count() as i64;
    assert!(followup_count < baseline_count);
    assert_eq!(
        int(followup.grand_total(&Measure::count())),
        followup_count,
        "the second native result depends on the model-selected threshold"
    );
    assert_eq!(
        RegistryStats::get(&reg.stats.executions),
        2,
        "baseline plus model-selected follow-up"
    );
}

#[tokio::test]
async fn a_refused_model_proposal_cannot_trigger_native_continuation() {
    let (reg, _) = fixture(1_000, 17);
    let graph = proposal_graph(&reg, Arc::new(RefusedProposalDouble));
    let host = Arc::new(GraphFlowHost::in_memory().with_graph("proposal", graph));

    let err = graph_flow(&host, json!({"graph": "proposal"}), z8run_plan(&reg).await)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("unsupported model proposal"),
        "{err}"
    );
    assert_eq!(
        RegistryStats::get(&reg.stats.executions),
        1,
        "only the baseline native fold ran; the refused proposal reached no continuation"
    );
}
