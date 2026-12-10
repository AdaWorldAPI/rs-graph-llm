//! Scheduled tasks for a flow host: a task list in the manner of a desktop
//! task scheduler, fired by z8run's cron ([`z8run_core::cron`]).
//!
//! This is LG flow's scheduler. A host (ps-studio, or any other z8run host)
//! supplies a [`TaskPolicy`]: which workflows and modes exist, which
//! definitions need an approval, and the domain-separation prefix of the
//! signed approval message. The scheduler owns everything else: the task list,
//! next fire times from the cron expression and the time zone, the approval
//! gate, skip reasons, the event history, and the file it is saved in.
//!
//! A task names a workflow, a mode, a cron expression and a time zone. A
//! definition the policy marks as needing approval runs only under a stored
//! **approval**: an Ed25519 signature, by the one key the host trusts, over
//! the SHA-384 digest of the task's definition. The scheduler never signs; an
//! external signer does, after its own check (report-rs runs OGAR's
//! `ReleaseApproval`: role, MFA, a recent sign-in). Editing the definition
//! changes the digest, so an edit clears the approval and the task skips
//! until it is approved again. In LG flow terms the approval is the task's
//! WHEN: checked when a fire time comes and again when the run begins.
//!
//! A fire time that is not acted on is recorded as a skip with its reason
//! (no approval, approval expired, previous run still going), never dropped
//! silently.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha384};
use uuid::Uuid;
use z8run_core::cron::{self, CronSchedule};

/// The longest approval the service accepts (matches OGAR's schedule cap).
pub const MAX_APPROVAL_S: u64 = 90 * 86_400;
/// How far in the future an approval's issue time may lie (clock skew).
pub const CLOCK_SKEW_S: u64 = 300;
/// Events kept per task, newest last.
pub const EVENTS_KEPT: usize = 100;

/// What a host decides about its tasks. The scheduler asks it; it never
/// stores anything.
pub trait TaskPolicy {
    /// The first line of every signed approval message. It separates this
    /// host's approvals from any other signature by the same key. Changing it
    /// invalidates every approval already issued.
    fn approval_context(&self) -> &'static str;

    /// Does this definition reach anything that needs an approval?
    fn needs_approval(&self, def: &TaskDef) -> bool;

    /// The host's own checks on a definition (known workflow, valid mode),
    /// on create, edit and load. The cron expression and the time zone are
    /// checked by the scheduler.
    fn check(&self, def: &TaskDef) -> Result<(), String>;
}

/// What an approval binds: everything that decides what a run does and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDef {
    pub workflow: String,
    pub mode: String,
    pub cron: String,
    pub timezone: String,
}

impl TaskDef {
    /// The definition as canonical JSON: these four keys, sorted, no spaces.
    pub fn canonical(&self) -> String {
        let m: BTreeMap<&str, &str> = [
            ("cron", self.cron.as_str()),
            ("mode", self.mode.as_str()),
            ("timezone", self.timezone.as_str()),
            ("workflow", self.workflow.as_str()),
        ]
        .into_iter()
        .collect();
        serde_json::to_string(&m).unwrap_or_default()
    }

    /// SHA-384 of [`Self::canonical`], lowercase hex.
    pub fn digest(&self) -> String {
        hex(&Sha384::digest(self.canonical().as_bytes()))
    }

    /// Parse the cron expression and the time zone.
    pub fn schedule(&self) -> Result<(CronSchedule, chrono_tz::Tz), String> {
        let c: CronSchedule = self
            .cron
            .parse()
            .map_err(|e| format!("cron `{}`: {e}", self.cron))?;
        Ok((c, cron::timezone(&self.timezone)?))
    }
}

/// A signed approval to run one task definition on its schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub task_id: Uuid,
    /// [`TaskDef::digest`] of the definition approved.
    pub digest: String,
    /// Who approved (attribution, as the signer names them).
    pub approver: String,
    pub issued_at: u64,
    pub expires_at: u64,
    /// Ed25519 signature over [`Approval::message`], lowercase hex.
    pub signature: String,
}

impl Approval {
    /// The bytes the signer signs, under the host's `context`
    /// ([`TaskPolicy::approval_context`]).
    pub fn message(&self, context: &str) -> String {
        format!(
            "{context}\n{}\n{}\n{}\n{}\n{}",
            self.task_id, self.digest, self.approver, self.issued_at, self.expires_at
        )
    }

    /// Check the signature and the bounds, at admission.
    pub fn verify(&self, key: &VerifyingKey, now: u64, context: &str) -> Result<(), String> {
        if self.approver.trim().is_empty() || self.approver.chars().any(char::is_control) {
            return Err("approver must be named".into());
        }
        if self.expires_at <= self.issued_at {
            return Err("approval expires before it is issued".into());
        }
        if self.expires_at - self.issued_at > MAX_APPROVAL_S {
            return Err("approval lifetime exceeds 90 days".into());
        }
        if self.issued_at > now + CLOCK_SKEW_S {
            return Err("approval issued in the future".into());
        }
        if self.expires_at <= now {
            return Err("approval already expired".into());
        }
        let sig = unhex(&self.signature)
            .and_then(|b| <[u8; 64]>::try_from(b.as_slice()).ok())
            .ok_or("signature is not 64 hex-encoded bytes")?;
        key.verify(
            self.message(context).as_bytes(),
            &Signature::from_bytes(&sig),
        )
        .map_err(|_| "signature does not verify against the trusted key".to_string())
    }
}

/// The trusted approver key from 32 hex-encoded bytes.
pub fn approver_key(hex_key: &str) -> Result<VerifyingKey, String> {
    let b = unhex(hex_key.trim())
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .ok_or("approver key is not 32 hex-encoded bytes")?;
    VerifyingKey::from_bytes(&b).map_err(|_| "approver key is not a valid Ed25519 key".into())
}

/// Why a fire time was not acted on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    NotApproved,
    ApprovalExpired,
    /// The stored approval does not match this definition or this key.
    ApprovalInvalid,
    PreviousRunStillRunning,
    /// Disabled between being due and getting its turn to run.
    Disabled,
    StartFailed,
}

/// One line of a task's history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub at: u64,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EventKind {
    Created {
        by: String,
    },
    Edited {
        by: String,
        approval_cleared: bool,
    },
    Enabled {
        by: String,
        enabled: bool,
    },
    Approved {
        approver: String,
        expires_at: u64,
    },
    ApprovalRevoked {
        by: String,
    },
    Started {
        run_id: Uuid,
        trigger: String,
    },
    Skipped {
        reason: SkipReason,
        detail: Option<String>,
    },
}

/// One scheduled task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: Uuid,
    pub name: String,
    #[serde(flatten)]
    pub def: TaskDef,
    pub enabled: bool,
    pub created_by: String,
    pub created_at: u64,
    pub approval: Option<Approval>,
    /// The most recent run this task started.
    pub last_run: Option<Uuid>,
    pub events: Vec<Event>,
}

impl Task {
    fn log(&mut self, at: u64, kind: EventKind) {
        self.events.push(Event { at, kind });
        let extra = self.events.len().saturating_sub(EVENTS_KEPT);
        self.events.drain(..extra);
    }

    /// May this task run now? `Ok` when the policy needs no approval for it,
    /// or under a valid approval.
    pub fn gate(
        &self,
        policy: &impl TaskPolicy,
        key: Option<&VerifyingKey>,
        now: u64,
    ) -> Result<(), SkipReason> {
        if !policy.needs_approval(&self.def) {
            return Ok(());
        }
        let (Some(a), Some(key)) = (&self.approval, key) else {
            return Err(SkipReason::NotApproved);
        };
        if a.task_id != self.id || a.digest != self.def.digest() {
            return Err(SkipReason::ApprovalInvalid);
        }
        if a.expires_at <= now {
            return Err(SkipReason::ApprovalExpired);
        }
        match a.verify(key, now, policy.approval_context()) {
            Ok(()) => Ok(()),
            Err(_) => Err(SkipReason::ApprovalInvalid),
        }
    }
}

/// What a caller sends to create or edit a task.
#[derive(Debug, Clone, Deserialize)]
pub struct TaskInput {
    pub name: String,
    #[serde(flatten)]
    pub def: TaskDef,
    pub enabled: bool,
}

/// What the scheduler decided for one due task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Start { task: Uuid, mode: String },
    Skip { task: Uuid, reason: SkipReason },
}

/// The task list, its next fire times, and where it is saved.
#[derive(Default)]
pub struct Book<P> {
    policy: P,
    tasks: BTreeMap<Uuid, Task>,
    /// Next fire time per enabled task, computed, never stored.
    next: BTreeMap<Uuid, DateTime<Utc>>,
    /// Tasks with a start accepted but not yet begun (waiting for the run
    /// lock). Counted as running, so a backlog cannot build up.
    pending: BTreeSet<Uuid>,
    file: Option<PathBuf>,
}

impl<P: TaskPolicy> Book<P> {
    /// An empty book that is not saved anywhere.
    pub fn new(policy: P) -> Self {
        Self {
            policy,
            tasks: BTreeMap::new(),
            next: BTreeMap::new(),
            pending: BTreeSet::new(),
            file: None,
        }
    }

    /// Load `tasks.json` from `dir` (an empty book when the file is absent).
    pub fn open(policy: P, dir: Option<&Path>, now: DateTime<Utc>) -> Result<Self, String> {
        let file = dir.map(|d| d.join("tasks.json"));
        let mut tasks = BTreeMap::new();
        if let Some(path) = &file {
            match std::fs::read(path) {
                Ok(b) => {
                    let list: Vec<Task> = serde_json::from_slice(&b)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    for t in list {
                        check(&policy, &t.name, &t.def)
                            .map_err(|e| format!("{}: {e}", path.display()))?;
                        tasks.insert(t.id, t);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        let mut book = Self {
            policy,
            tasks,
            next: BTreeMap::new(),
            pending: BTreeSet::new(),
            file,
        };
        let ids: Vec<Uuid> = book.tasks.keys().copied().collect();
        for id in ids {
            book.reschedule(id, now);
        }
        Ok(book)
    }

    /// The host's policy.
    pub fn policy(&self) -> &P {
        &self.policy
    }

    /// May this task run now? See [`Task::gate`].
    pub fn gate(&self, t: &Task, key: Option<&VerifyingKey>, now: u64) -> Result<(), SkipReason> {
        t.gate(&self.policy, key, now)
    }

    pub fn persisted(&self) -> bool {
        self.file.is_some()
    }

    pub fn list(&self) -> impl Iterator<Item = &Task> {
        self.tasks.values()
    }

    pub fn get(&self, id: Uuid) -> Option<&Task> {
        self.tasks.get(&id)
    }

    pub fn next_fire(&self, id: Uuid) -> Option<DateTime<Utc>> {
        self.next.get(&id).copied()
    }

    fn reschedule(&mut self, id: Uuid, after: DateTime<Utc>) {
        self.next.remove(&id);
        let Some(t) = self.tasks.get(&id) else { return };
        if !t.enabled {
            return;
        }
        if let Ok((c, tz)) = t.def.schedule() {
            if let Some(at) = c.next_after(after, tz) {
                self.next.insert(id, at);
            }
        }
    }

    /// Write the list (temporary file, then rename). No-op without a file.
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = &self.file else {
            return Ok(());
        };
        let list: Vec<&Task> = self.tasks.values().collect();
        let bytes = serde_json::to_vec_pretty(&list).map_err(|e| e.to_string())?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)
            .and_then(|()| std::fs::rename(&tmp, path))
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn create(
        &mut self,
        input: TaskInput,
        by: &str,
        now: DateTime<Utc>,
    ) -> Result<Uuid, String> {
        check(&self.policy, &input.name, &input.def)?;
        let id = Uuid::now_v7();
        let at = secs(now);
        let mut t = Task {
            id,
            name: input.name,
            def: input.def,
            enabled: input.enabled,
            created_by: by.to_string(),
            created_at: at,
            approval: None,
            last_run: None,
            events: Vec::new(),
        };
        t.log(at, EventKind::Created { by: by.to_string() });
        self.tasks.insert(id, t);
        self.reschedule(id, now);
        Ok(id)
    }

    /// Edit a task. A changed definition clears its approval.
    pub fn edit(
        &mut self,
        id: Uuid,
        input: TaskInput,
        by: &str,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        check(&self.policy, &input.name, &input.def)?;
        let at = secs(now);
        let t = self.tasks.get_mut(&id).ok_or("unknown task")?;
        let changed = t.def != input.def;
        let cleared = changed && t.approval.is_some();
        if changed {
            t.approval = None;
        }
        if changed || t.name != input.name {
            t.log(
                at,
                EventKind::Edited {
                    by: by.to_string(),
                    approval_cleared: cleared,
                },
            );
        }
        if t.enabled != input.enabled {
            t.log(
                at,
                EventKind::Enabled {
                    by: by.to_string(),
                    enabled: input.enabled,
                },
            );
        }
        t.name = input.name;
        t.def = input.def;
        t.enabled = input.enabled;
        self.reschedule(id, now);
        Ok(())
    }

    pub fn delete(&mut self, id: Uuid) -> bool {
        self.next.remove(&id);
        self.pending.remove(&id);
        self.tasks.remove(&id).is_some()
    }

    /// Store a signed approval after checking it against the trusted key and
    /// the task's current definition.
    pub fn approve(
        &mut self,
        id: Uuid,
        a: Approval,
        key: Option<&VerifyingKey>,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let key = key.ok_or("no approver key configured")?;
        let at = secs(now);
        let t = self.tasks.get_mut(&id).ok_or("unknown task")?;
        if a.task_id != id {
            return Err("approval names another task".into());
        }
        if a.digest != t.def.digest() {
            return Err("approval is for a different definition of this task".into());
        }
        a.verify(key, at, self.policy.approval_context())?;
        t.log(
            at,
            EventKind::Approved {
                approver: a.approver.clone(),
                expires_at: a.expires_at,
            },
        );
        t.approval = Some(a);
        Ok(())
    }

    pub fn revoke(&mut self, id: Uuid, by: &str, now: DateTime<Utc>) -> Result<(), String> {
        let t = self.tasks.get_mut(&id).ok_or("unknown task")?;
        if t.approval.take().is_some() {
            t.log(secs(now), EventKind::ApprovalRevoked { by: by.to_string() });
        }
        Ok(())
    }

    /// The tasks whose fire time has come, each with a decision; advances
    /// their next fire time past `now`. `running` says whether a run is
    /// still going. Skips are logged here; starts are logged by
    /// [`Book::started`] once the run exists.
    pub fn due(
        &mut self,
        now: DateTime<Utc>,
        key: Option<&VerifyingKey>,
        running: impl Fn(Uuid) -> bool,
    ) -> Vec<Decision> {
        let due: Vec<Uuid> = self
            .next
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(id, _)| *id)
            .collect();
        let at = secs(now);
        let mut out = Vec::new();
        for id in due {
            self.reschedule(id, now);
            let waiting = self.pending.contains(&id);
            let Some(t) = self.tasks.get_mut(&id) else {
                continue;
            };
            let decision = match t.gate(&self.policy, key, at) {
                Err(reason) => Err(reason),
                Ok(()) if waiting || t.last_run.is_some_and(&running) => {
                    Err(SkipReason::PreviousRunStillRunning)
                }
                Ok(()) => Ok(t.def.mode.clone()),
            };
            match decision {
                Ok(mode) => {
                    self.pending.insert(id);
                    out.push(Decision::Start { task: id, mode });
                }
                Err(reason) => {
                    t.log(
                        at,
                        EventKind::Skipped {
                            reason: reason.clone(),
                            detail: None,
                        },
                    );
                    out.push(Decision::Skip { task: id, reason });
                }
            }
        }
        out
    }

    /// Reserve a manual start: `false` if a start is already waiting.
    pub fn reserve(&mut self, id: Uuid) -> bool {
        self.tasks.contains_key(&id) && self.pending.insert(id)
    }

    /// Check again, once the run lock is held, that the task may start: it
    /// still exists, is enabled (for a scheduled start) and passes the gate.
    /// Returns the mode to run. A refusal is logged and releases the
    /// reservation.
    pub fn recheck(
        &mut self,
        id: Uuid,
        key: Option<&VerifyingKey>,
        now: DateTime<Utc>,
        scheduled: bool,
    ) -> Result<String, String> {
        let at = secs(now);
        let Some(t) = self.tasks.get_mut(&id) else {
            self.pending.remove(&id);
            return Err("task deleted before it could start".into());
        };
        let reason = if scheduled && !t.enabled {
            Some(SkipReason::Disabled)
        } else {
            t.gate(&self.policy, key, at).err()
        };
        match reason {
            None => Ok(t.def.mode.clone()),
            Some(reason) => {
                t.log(
                    at,
                    EventKind::Skipped {
                        reason: reason.clone(),
                        detail: None,
                    },
                );
                self.pending.remove(&id);
                Err(serde_json::to_value(&reason)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default())
            }
        }
    }

    /// Release a reservation without a run.
    pub fn release(&mut self, id: Uuid) {
        self.pending.remove(&id);
    }

    /// Record that a task started a run.
    pub fn started(&mut self, id: Uuid, run_id: Uuid, trigger: &str, now: DateTime<Utc>) {
        self.pending.remove(&id);
        if let Some(t) = self.tasks.get_mut(&id) {
            t.last_run = Some(run_id);
            t.log(
                secs(now),
                EventKind::Started {
                    run_id,
                    trigger: trigger.to_string(),
                },
            );
        }
    }

    /// Record that a start was refused by the engine.
    pub fn start_failed(&mut self, id: Uuid, error: &str, now: DateTime<Utc>) {
        self.pending.remove(&id);
        if let Some(t) = self.tasks.get_mut(&id) {
            t.log(
                secs(now),
                EventKind::Skipped {
                    reason: SkipReason::StartFailed,
                    detail: Some(error.to_string()),
                },
            );
        }
    }
}

/// The checks every task passes, on create, edit and load.
fn check(policy: &impl TaskPolicy, name: &str, def: &TaskDef) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err("name must be 1 to 120 printable characters".into());
    }
    policy.check(def)?;
    def.schedule().map(|_| ())
}

fn secs(t: DateTime<Utc>) -> u64 {
    u64::try_from(t.timestamp()).unwrap_or(0)
}

/// Seconds since the epoch as a UTC time.
pub fn at(s: u64) -> DateTime<Utc> {
    Utc.timestamp_opt(i64::try_from(s).unwrap_or(0), 0)
        .single()
        .unwrap_or_default()
}

/// The legacy interval schedule as a cron expression, when it is one exactly.
pub fn interval_as_cron(interval_s: u64) -> Option<String> {
    if interval_s == 0 || !interval_s.is_multiple_of(60) {
        return None;
    }
    let m = interval_s / 60;
    if m < 60 && 60 % m == 0 {
        return Some(if m == 1 {
            "* * * * *".into()
        } else {
            format!("*/{m} * * * *")
        });
    }
    if !m.is_multiple_of(60) {
        return None;
    }
    let h = m / 60;
    if h < 24 && 24 % h == 0 {
        return Some(if h == 1 {
            "0 * * * *".into()
        } else {
            format!("0 */{h} * * *")
        });
    }
    (h == 24).then(|| "0 0 * * *".into())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// A host with one workflow, `report`; `Offline` needs no approval.
    #[derive(Default)]
    struct Host;
    impl TaskPolicy for Host {
        fn approval_context(&self) -> &'static str {
            "test task approval v1"
        }
        fn needs_approval(&self, def: &TaskDef) -> bool {
            def.mode != "Offline"
        }
        fn check(&self, def: &TaskDef) -> Result<(), String> {
            if def.workflow != "report" {
                return Err(format!("unknown workflow `{}`", def.workflow));
            }
            if !matches!(def.mode.as_str(), "Offline" | "Tenant" | "Native") {
                return Err(format!("unknown mode `{}`", def.mode));
            }
            Ok(())
        }
    }

    fn def(mode: &str, cron: &str) -> TaskDef {
        TaskDef {
            workflow: "report".into(),
            mode: mode.into(),
            cron: cron.into(),
            timezone: "Europe/Berlin".into(),
        }
    }

    fn input(mode: &str, cron: &str) -> TaskInput {
        TaskInput {
            name: "Lizenzbericht".into(),
            def: def(mode, cron),
            enabled: true,
        }
    }

    fn t0() -> DateTime<Utc> {
        // Wednesday 2026-12-09 05:58 UTC = 06:58 Berlin.
        Utc.with_ymd_and_hms(2026, 12, 9, 5, 58, 0).unwrap()
    }

    fn signer() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn sign(k: &SigningKey, task: Uuid, digest: &str, issued: u64, expires: u64) -> Approval {
        let mut a = Approval {
            task_id: task,
            digest: digest.into(),
            approver: "admin".into(),
            issued_at: issued,
            expires_at: expires,
            signature: String::new(),
        };
        a.signature = hex(&k
            .sign(a.message(Host.approval_context()).as_bytes())
            .to_bytes());
        a
    }

    #[test]
    fn digest_covers_every_field_and_ignores_nothing_else() {
        let a = def("Tenant", "0 7 * * *");
        assert_eq!(a.digest().len(), 96);
        for b in [
            def("Offline", "0 7 * * *"),
            def("Tenant", "0 8 * * *"),
            TaskDef {
                timezone: "UTC".into(),
                ..a.clone()
            },
        ] {
            assert_ne!(a.digest(), b.digest());
        }
        assert_eq!(a.digest(), a.clone().digest());
        assert_eq!(
            a.canonical(),
            r#"{"cron":"0 7 * * *","mode":"Tenant","timezone":"Europe/Berlin","workflow":"report"}"#
        );
    }

    #[test]
    fn a_fixture_task_fires_at_its_time_and_not_before() {
        let mut b = Book::new(Host);
        let id = b
            .create(input("Offline", "0 7 * * *"), "admin", t0())
            .unwrap();
        assert!(b
            .due(t0() + chrono::Duration::minutes(1), None, |_| false)
            .is_empty());
        let d = b.due(t0() + chrono::Duration::minutes(2), None, |_| false);
        assert_eq!(
            d,
            vec![Decision::Start {
                task: id,
                mode: "Offline".into()
            }]
        );
        // Advanced to tomorrow: nothing more today.
        assert!(b
            .due(t0() + chrono::Duration::minutes(3), None, |_| false)
            .is_empty());
        assert_eq!(
            b.next_fire(id),
            Some(Utc.with_ymd_and_hms(2026, 12, 10, 6, 0, 0).unwrap())
        );
    }

    #[test]
    fn a_tenant_task_skips_without_approval_and_says_so() {
        let mut b = Book::new(Host);
        let k = signer();
        let id = b
            .create(input("Tenant", "0 7 * * *"), "admin", t0())
            .unwrap();
        let d = b.due(
            t0() + chrono::Duration::minutes(2),
            Some(&k.verifying_key()),
            |_| false,
        );
        assert_eq!(
            d,
            vec![Decision::Skip {
                task: id,
                reason: SkipReason::NotApproved
            }]
        );
        assert!(matches!(
            b.get(id).unwrap().events.last().unwrap().kind,
            EventKind::Skipped {
                reason: SkipReason::NotApproved,
                ..
            }
        ));
    }

    #[test]
    fn a_signed_approval_lets_a_tenant_task_run_and_an_edit_clears_it() {
        let mut b = Book::new(Host);
        let k = signer();
        let vk = k.verifying_key();
        let id = b
            .create(input("Tenant", "0 7 * * *"), "admin", t0())
            .unwrap();
        let now = secs(t0());
        let digest = b.get(id).unwrap().def.digest();
        b.approve(
            id,
            sign(&k, id, &digest, now, now + 86_400),
            Some(&vk),
            t0(),
        )
        .unwrap();
        let d = b.due(t0() + chrono::Duration::minutes(2), Some(&vk), |_| false);
        assert_eq!(
            d,
            vec![Decision::Start {
                task: id,
                mode: "Tenant".into()
            }]
        );

        b.edit(id, input("Tenant", "0 9 * * *"), "admin", t0())
            .unwrap();
        assert!(b.get(id).unwrap().approval.is_none());
        let d = b.due(
            Utc.with_ymd_and_hms(2026, 12, 10, 8, 0, 0).unwrap(),
            Some(&vk),
            |_| false,
        );
        assert_eq!(
            d,
            vec![Decision::Skip {
                task: id,
                reason: SkipReason::NotApproved
            }]
        );
    }

    #[test]
    fn approvals_are_refused_unless_signed_by_the_trusted_key_for_this_definition() {
        let mut b = Book::new(Host);
        let k = signer();
        let vk = k.verifying_key();
        let other = SigningKey::from_bytes(&[9u8; 32]);
        let id = b
            .create(input("Tenant", "0 7 * * *"), "admin", t0())
            .unwrap();
        let now = secs(t0());
        let digest = b.get(id).unwrap().def.digest();
        let wrong_def = def("Tenant", "* * * * *").digest();
        assert!(b
            .approve(
                id,
                sign(&other, id, &digest, now, now + 60),
                Some(&vk),
                t0()
            )
            .is_err());
        assert!(b
            .approve(id, sign(&k, id, &wrong_def, now, now + 60), Some(&vk), t0())
            .is_err());
        assert!(b
            .approve(
                id,
                sign(&k, Uuid::nil(), &digest, now, now + 60),
                Some(&vk),
                t0()
            )
            .is_err());
        assert!(b
            .approve(
                id,
                sign(&k, id, &digest, now, now + MAX_APPROVAL_S + 1),
                Some(&vk),
                t0()
            )
            .is_err());
        assert!(b
            .approve(
                id,
                sign(&k, id, &digest, now - 120, now - 60),
                Some(&vk),
                t0()
            )
            .is_err());
        let mut tampered = sign(&k, id, &digest, now, now + 60);
        tampered.approver = "someone else".into();
        assert!(b.approve(id, tampered, Some(&vk), t0()).is_err());
        assert!(b
            .approve(id, sign(&k, id, &digest, now, now + 60), None, t0())
            .is_err());
        assert!(b.get(id).unwrap().approval.is_none());
        b.approve(
            id,
            sign(&k, id, &digest, now, now + MAX_APPROVAL_S),
            Some(&vk),
            t0(),
        )
        .unwrap();
    }

    #[test]
    fn an_approval_signed_under_another_hosts_context_is_refused() {
        // Same key, same task and digest, but signed for a different host.
        let mut b = Book::new(Host);
        let k = signer();
        let vk = k.verifying_key();
        let id = b
            .create(input("Tenant", "0 7 * * *"), "admin", t0())
            .unwrap();
        let now = secs(t0());
        let digest = b.get(id).unwrap().def.digest();
        let mut a = sign(&k, id, &digest, now, now + 60);
        a.signature = hex(&k
            .sign(a.message("other host approval v1").as_bytes())
            .to_bytes());
        assert!(b.approve(id, a, Some(&vk), t0()).is_err());
        b.approve(id, sign(&k, id, &digest, now, now + 60), Some(&vk), t0())
            .unwrap();
    }

    #[test]
    fn an_approval_stops_counting_if_the_saved_definition_changes_under_it() {
        // tasks.json edited by hand: the approval stays, the definition moves.
        let mut b = Book::new(Host);
        let k = signer();
        let vk = k.verifying_key();
        let id = b
            .create(input("Tenant", "0 7 * * *"), "admin", t0())
            .unwrap();
        let now = secs(t0());
        let digest = b.get(id).unwrap().def.digest();
        b.approve(
            id,
            sign(&k, id, &digest, now, now + 86_400),
            Some(&vk),
            t0(),
        )
        .unwrap();
        b.tasks.get_mut(&id).unwrap().def.mode = "Native".into();
        let d = b.due(t0() + chrono::Duration::minutes(2), Some(&vk), |_| false);
        assert_eq!(
            d,
            vec![Decision::Skip {
                task: id,
                reason: SkipReason::ApprovalInvalid
            }]
        );
    }

    #[test]
    fn an_expired_approval_skips_with_its_own_reason() {
        let mut b = Book::new(Host);
        let k = signer();
        let vk = k.verifying_key();
        let id = b
            .create(input("Tenant", "0 7 * * *"), "admin", t0())
            .unwrap();
        let now = secs(t0());
        let digest = b.get(id).unwrap().def.digest();
        b.approve(id, sign(&k, id, &digest, now, now + 60), Some(&vk), t0())
            .unwrap();
        let d = b.due(t0() + chrono::Duration::minutes(2), Some(&vk), |_| false);
        assert_eq!(
            d,
            vec![Decision::Skip {
                task: id,
                reason: SkipReason::ApprovalExpired
            }]
        );
    }

    #[test]
    fn a_running_previous_instance_skips_the_next_fire() {
        let mut b = Book::new(Host);
        let id = b
            .create(input("Offline", "*/5 * * * *"), "admin", t0())
            .unwrap();
        let run = Uuid::now_v7();
        b.started(id, run, "zeitplan", t0());
        let d = b.due(t0() + chrono::Duration::minutes(2), None, |r| r == run);
        assert_eq!(
            d,
            vec![Decision::Skip {
                task: id,
                reason: SkipReason::PreviousRunStillRunning
            }]
        );
        let d = b.due(t0() + chrono::Duration::minutes(7), None, |_| false);
        assert_eq!(
            d,
            vec![Decision::Start {
                task: id,
                mode: "Offline".into()
            }]
        );
    }

    #[test]
    fn a_start_still_waiting_for_its_turn_blocks_the_next_fire() {
        let mut b = Book::new(Host);
        let id = b
            .create(input("Offline", "* * * * *"), "admin", t0())
            .unwrap();
        let first = b.due(t0() + chrono::Duration::minutes(1), None, |_| false);
        assert_eq!(
            first,
            vec![Decision::Start {
                task: id,
                mode: "Offline".into()
            }]
        );
        // Not started yet (another workflow holds the run lock).
        let d = b.due(t0() + chrono::Duration::minutes(2), None, |_| false);
        assert_eq!(
            d,
            vec![Decision::Skip {
                task: id,
                reason: SkipReason::PreviousRunStillRunning
            }]
        );
        assert!(!b.reserve(id));
        b.started(id, Uuid::now_v7(), "zeitplan", t0());
        let d = b.due(t0() + chrono::Duration::minutes(3), None, |_| false);
        assert_eq!(
            d,
            vec![Decision::Start {
                task: id,
                mode: "Offline".into()
            }]
        );
    }

    #[test]
    fn the_recheck_at_start_sees_a_revoke_or_disable_made_while_waiting() {
        let mut b = Book::new(Host);
        let k = signer();
        let vk = k.verifying_key();
        let id = b
            .create(input("Tenant", "0 7 * * *"), "admin", t0())
            .unwrap();
        let now = secs(t0());
        let digest = b.get(id).unwrap().def.digest();
        b.approve(
            id,
            sign(&k, id, &digest, now, now + 86_400),
            Some(&vk),
            t0(),
        )
        .unwrap();
        assert_eq!(
            b.recheck(id, Some(&vk), t0(), true).as_deref(),
            Ok("Tenant")
        );
        b.revoke(id, "admin", t0()).unwrap();
        assert!(b.recheck(id, Some(&vk), t0(), true).is_err());

        let f = b
            .create(input("Offline", "0 7 * * *"), "admin", t0())
            .unwrap();
        let mut off = input("Offline", "0 7 * * *");
        off.enabled = false;
        b.edit(f, off, "admin", t0()).unwrap();
        assert!(b.recheck(f, None, t0(), true).is_err());
        assert!(b.recheck(f, None, t0(), false).is_ok());
        assert!(b.recheck(Uuid::nil(), None, t0(), true).is_err());
    }

    #[test]
    fn a_disabled_task_never_fires() {
        let mut b = Book::new(Host);
        let mut i = input("Offline", "* * * * *");
        i.enabled = false;
        let id = b.create(i, "admin", t0()).unwrap();
        assert!(b.next_fire(id).is_none());
        assert!(b
            .due(t0() + chrono::Duration::hours(1), None, |_| false)
            .is_empty());
    }

    #[test]
    fn bad_definitions_are_refused() {
        let mut b = Book::new(Host);
        assert!(b.create(input("Offline", "61 * * * *"), "a", t0()).is_err());
        assert!(b.create(input("Bogus", "0 7 * * *"), "a", t0()).is_err());
        let mut i = input("Offline", "0 7 * * *");
        i.def.timezone = "Mars/Olympus".into();
        assert!(b.create(i, "a", t0()).is_err());
        let mut i = input("Offline", "0 7 * * *");
        i.def.workflow = "other".into();
        assert!(b.create(i, "a", t0()).is_err());
        assert_eq!(b.list().count(), 0);
    }

    #[test]
    fn the_book_survives_a_restart() {
        // The directory does not exist yet: saving creates it.
        let dir = std::env::temp_dir().join(format!("schedule-tasks-{}", Uuid::now_v7().simple()));
        let mut b = Book::open(Host, Some(&dir), t0()).unwrap();
        let id = b
            .create(input("Offline", "0 7 * * *"), "admin", t0())
            .unwrap();
        b.save().unwrap();
        let again = Book::open(Host, Some(&dir), t0()).unwrap();
        assert_eq!(again.get(id).unwrap().def, b.get(id).unwrap().def);
        assert_eq!(again.next_fire(id), b.next_fire(id));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_exact_intervals_become_cron() {
        assert_eq!(interval_as_cron(60).as_deref(), Some("* * * * *"));
        assert_eq!(interval_as_cron(900).as_deref(), Some("*/15 * * * *"));
        assert_eq!(interval_as_cron(3600).as_deref(), Some("0 * * * *"));
        assert_eq!(interval_as_cron(6 * 3600).as_deref(), Some("0 */6 * * *"));
        assert_eq!(interval_as_cron(86_400).as_deref(), Some("0 0 * * *"));
        assert_eq!(interval_as_cron(7 * 60), None);
        assert_eq!(interval_as_cron(5 * 3600), None);
        assert_eq!(interval_as_cron(90), None);
        assert_eq!(interval_as_cron(2 * 86_400), None);
    }
}
