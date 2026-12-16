//! A command or tool call that left its run: its result starts a chat turn of its own (Go's store/shell.go).

use super::*;

impl Store {
    /// Go's HasSteers: a message waiting for this run's next model request.
    pub fn has_steers(&self, run: &str) -> Result<bool, JournalError> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE state='steer' AND json_extract(input,'$.parentRunID')=?)",
            [run],
            |row| row.get(0),
        )?)
    }

    /// Go's QueueShell: starts a chat turn with the result of a command that left its run.
    pub fn queue_shell(
        &mut self,
        run: &str,
        thread: &str,
        agent: &str,
        call: &str,
        command: &str,
        output: &str,
        failed: bool,
    ) -> Result<(), JournalError> {
        let outcome = if failed {
            "failed or was stopped"
        } else {
            "finished"
        };
        let text = format!(
            "A command or tool call you left running in the background {outcome}.\nRan: {}\nOutput:\n{}\nUse this to move the task forward.",
            bounded(command.to_owned(), 2048),
            group::wrap("command output", output),
        );
        let id = format!("shell:{}:{call}", run);
        let tx = self.recovery_tx()?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE id=?)",
            [&id],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(());
        }
        let work = Work {
            trigger: "follow_up".to_owned(),
            parent_run_id: Some(run.to_owned()),
            message: Message {
                id,
                thread_id: thread.to_owned(),
                role: "system".to_owned(),
                created_at: clock::utc(&tx)?,
                parts: Some(vec![Part {
                    kind: "text".to_owned(),
                    text: Some(text),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            ..Default::default()
        };
        schedule::queue_follow_up(&tx, &work, agent)?;
        tx.commit()?;
        Ok(())
    }
}
