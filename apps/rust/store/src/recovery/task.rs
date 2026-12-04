//! Go's `task.go`: durable multi-stage tasks that checkpoint and continue.
use super::*;
use crate::journal;
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Checkpoint {
    pub goal: String,
    pub next: String,
    pub evidence: String,
    #[serde(rename = "after_seconds")]
    pub after: i64,
    #[serde(rename = "wait_for_user")]
    pub wait: bool,
}

/// Go's `Task`: one resumable task as the model sees it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    #[serde(rename = "conversationID")]
    pub thread_id: String,
    pub status: String,
    pub generation: i64,
    #[serde(rename = "jobID")]
    pub job_id: String,
    pub tools: i64,
    pub output: i64,
    pub goal: String,
    pub next: String,
    pub evidence: String,
    #[serde(rename = "after_seconds")]
    pub after: i64,
    #[serde(rename = "wait_for_user")]
    pub wait: bool,
}

impl Checkpoint {
    /// Go's `stageLimit`: monitors continue far longer than immediate steps.
    pub fn stage_limit(&self) -> i64 {
        if self.after >= 60 { 288 } else { 8 }
    }

    pub fn valid(&self) -> bool {
        !self.goal.trim().is_empty()
            && self.goal.len() <= 4096
            && !self.next.trim().is_empty()
            && self.next.len() <= 8192
            && self.evidence.len() <= 8192
            && (0..=604_800).contains(&self.after)
    }
}

impl Task {
    fn set_checkpoint(&mut self, checkpoint: &Checkpoint) {
        self.goal.clone_from(&checkpoint.goal);
        self.next.clone_from(&checkpoint.next);
        self.evidence.clone_from(&checkpoint.evidence);
        self.after = checkpoint.after;
        self.wait = checkpoint.wait;
    }
}

fn read_task(db: &Connection, id: &str) -> Result<Task, JournalError> {
    let (data, status): (String, String) =
        db.query_row("SELECT data,status FROM tasks WHERE id=?", [id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    let mut task: Task = decode(&data)?;
    task.status = status;
    Ok(task)
}

fn save_task(tx: &Transaction<'_>, task: &Task, due: Option<i64>) -> Result<(), JournalError> {
    tx.execute(
        "INSERT INTO tasks(id,agent_id,thread_id,status,next_at,data) VALUES(?,?,?,?,?,?)
         ON CONFLICT(id) DO UPDATE SET status=excluded.status,next_at=excluded.next_at,data=excluded.data",
        params![
            task.id,
            task.agent_id,
            task.thread_id,
            task.status,
            due,
            journal::encoded(task)?
        ],
    )?;
    Ok(())
}

/// Go's `sealTask`: records a finished stage's checkpoint or outcome.
pub(crate) fn seal_task(
    tx: &RecoveryTx<'_>,
    run: &mut Run,
    checkpoint: Option<&Checkpoint>,
    tools: i64,
    output: i64,
) -> Result<(), JournalError> {
    if checkpoint.is_some() {
        let peers: i64 = tx.query_row(
            "SELECT count(*) FROM deliveries WHERE json_extract(data,'$.parentRunID')=? AND json_extract(data,'$.status')='queued'",
            [&run.id],
            |row| row.get(0),
        )?;
        if peers > 0 {
            return Err(JournalError::InvalidRun);
        }
    }
    let mut task = match &run.task_id {
        Some(id) => {
            let task = read_task(tx, id)?;
            if task.status == "cancelled" {
                return Ok(());
            }
            if task.job_id != run.job_id
                || task.status != "running" && (task.status != "ready" || run.status != "completed")
            {
                return Err(JournalError::InvalidRun);
            }
            task
        }
        None if checkpoint.is_some() && run.status == "completed" => Task {
            id: format!("task:{}", run.id),
            agent_id: run.agent_id.clone(),
            thread_id: run.conversation_id.clone(),
            job_id: run.job_id.clone(),
            ..Default::default()
        },
        None => return Ok(()),
    };
    task.tools += tools;
    task.output += output;
    if run.status != "completed" {
        task.status = "needs_review".to_owned();
        if run.status == "cancelled" {
            task.status = "cancelled".to_owned();
        }
        return save_task(tx, &task, None);
    }
    let Some(checkpoint) = checkpoint else {
        task.status = "completed".to_owned();
        return save_task(tx, &task, None);
    };
    if !checkpoint.valid() || task.generation >= checkpoint.stage_limit() || task.output > 256 << 10
    {
        return Err(JournalError::InvalidRun);
    }
    let unresolved: i64 = tx.query_row(
        "SELECT count(*) FROM effects WHERE run_id=? AND status!='returned'",
        [&run.id],
        |row| row.get(0),
    )?;
    if unresolved > 0 {
        return Err(JournalError::InvalidRun);
    }
    task.set_checkpoint(checkpoint);
    task.generation += 1;
    task.status = "sleeping".to_owned();
    let mut due = Some(clock::millis() / 1000 + checkpoint.after.max(1));
    if checkpoint.wait {
        task.status = "parked".to_owned();
        due = None;
    }
    run.task_id = Some(task.id.clone());
    save_task(tx, &task, due)
}

impl Store {
    /// Go's `StartTask`: the due continuation takes ownership of its task.
    pub fn start_task(&mut self, work: &Work) -> Result<Task, JournalError> {
        let tx = self.recovery_tx()?;
        let mut task = read_task(&tx, &work.task_id)?;
        if task.status != "ready"
            || task.job_id != work.message.id
            || task.generation != work.generation
        {
            return Err(JournalError::InvalidRun);
        }
        task.status = "running".to_owned();
        save_task(&tx, &task, None)?;
        tx.commit()?;
        Ok(task)
    }

    pub fn tasks(&self, owner: &str, thread: &str) -> Result<Vec<Task>, JournalError> {
        recovery_rows_with(
            &self.0,
            "SELECT data FROM tasks WHERE agent_id=? AND thread_id=? ORDER BY rowid DESC LIMIT 64",
            params![owner, thread],
        )
    }

    /// Go's `CancelTask`: seals the task and withdraws its queued continuation.
    pub fn cancel_task(
        &mut self,
        owner: &str,
        thread: &str,
        id: &str,
    ) -> Result<String, JournalError> {
        let tx = self.recovery_tx()?;
        let mut task = read_task(&tx, id)?;
        if task.agent_id != owner || task.thread_id != thread {
            return Err(JournalError::InvalidRun);
        }
        task.status = "cancelled".to_owned();
        save_task(&tx, &task, None)?;
        let withdrawn = tx.execute(
            "UPDATE jobs SET state='done' WHERE id=? AND state='queued'",
            [&task.job_id],
        )?;
        let run = runs::new_run(&tx, &task.job_id, thread, owner, "task")?;
        if withdrawn > 0 {
            finish_runs(&tx, &task.job_id)?;
        }
        tx.commit()?;
        Ok(run.id)
    }

    /// Go's `ResumeTask`: a parked or reviewed task takes a new checkpoint.
    pub fn resume_task(
        &mut self,
        owner: &str,
        thread: &str,
        id: &str,
        checkpoint: &Checkpoint,
    ) -> Result<(), JournalError> {
        if !checkpoint.valid() {
            return Err(JournalError::InvalidRun);
        }
        let tx = self.recovery_tx()?;
        let mut task = read_task(&tx, id)?;
        if task.agent_id != owner || task.thread_id != thread {
            return Err(JournalError::InvalidRun);
        }
        if task.status != "parked" && task.status != "needs_review" {
            return Err(JournalError::InvalidRun);
        }
        if task.generation >= checkpoint.stage_limit() || task.output >= 256 << 10 {
            return Err(JournalError::InvalidRun);
        }
        task.set_checkpoint(checkpoint);
        task.generation += 1;
        task.status = "sleeping".to_owned();
        save_task(&tx, &task, Some(clock::millis() / 1000 + 1))?;
        tx.commit()?;
        Ok(())
    }

    /// Go's `ScheduleTasks`: queues due continuations while a thread is idle.
    pub fn schedule_tasks(&mut self) -> Result<(), JournalError> {
        let now = clock::millis() / 1000;
        let tx = self.recovery_tx()?;
        let due: Vec<Task> = recovery_rows_with(
            &tx,
            "SELECT data FROM tasks WHERE status='sleeping' AND next_at<=?
             AND NOT EXISTS(SELECT 1 FROM jobs WHERE thread_id=tasks.thread_id AND state IN('queued','running'))
             ORDER BY next_at,id LIMIT 32",
            [now],
        )?;
        for mut task in due {
            let member: i64 = tx.query_row(
                "SELECT count(*) FROM thread_members WHERE thread_id=? AND agent_id=?",
                params![task.thread_id, task.agent_id],
                |row| row.get(0),
            )?;
            if member == 0 {
                task.status = "cancelled".to_owned();
                save_task(&tx, &task, None)?;
                continue;
            }
            let busy: i64 = tx.query_row(
                "SELECT count(*) FROM jobs WHERE thread_id=? AND state IN('queued','running')",
                [&task.thread_id],
                |row| row.get(0),
            )?;
            if busy > 0 {
                continue;
            }
            let id = format!("task:{}:{}", task.id, task.generation);
            let text = format!(
                "Continue the established task from its sealed checkpoint, not by replaying previous calls. Tool returns are not proof of an external effect; verify its state before repeating anything. Checkpoint data:\n{}",
                journal::encoded(&task)?
            );
            let work = Work {
                trigger: "task".to_owned(),
                task_id: task.id.clone(),
                generation: task.generation,
                targets: Some(vec![task.agent_id.clone()]),
                routing: "explicit".to_owned(),
                message: Message {
                    id,
                    thread_id: task.thread_id.clone(),
                    role: "system".to_owned(),
                    created_at: clock::utc(&tx)?,
                    parts: Some(vec![Part {
                        kind: "text".to_owned(),
                        text: Some(bounded(text, 8192)),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                ..Default::default()
            };
            super::peer::queue(&tx, &work, &task.agent_id)?;
            task.job_id = work.message.id.clone();
            task.status = "ready".to_owned();
            save_task(&tx, &task, None)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Go's `PendingEffects`: effects that may or may not have run.
    pub fn pending_effects(&self, run: &str) -> rusqlite::Result<i64> {
        self.0.query_row(
            "SELECT count(*) FROM effects WHERE run_id=? AND status!='returned'",
            [run],
            |row| row.get(0),
        )
    }
}
