//! Taking up a run that is over, and a saved run under a setup it was not saved
//! with.

use super::*;

/// What a host decides anew each time it starts a run. None of it is taken from
/// the saved one: limits, prices and permissions are the current ones, and each
/// is looked at again before every action.
const ANEW: [&str; 3] = ["access", "budget", "pricing"];

/// What the messages of an open turn are written for. A turn cannot go on when
/// one of these is not what it was.
const OPEN_TURN: [&str; 7] = [
    "agents",
    "binding_version",
    "gameplan",
    "orchestrator_prompt",
    "prompts",
    "tool_results_in_history",
    "tools",
];

/// How many calls of a dropped turn are recounted.
const RECOUNTED: usize = 20;

impl SessionRun {
    /// Go on with a run that stopped short: one that was cancelled, that failed,
    /// or that ran out of budget.
    ///
    /// What was said and done stays, and a turn that was under way goes on where
    /// it was. Every [`RunControl`] handed out before works again. A budget
    /// counts over the whole of a run, so one that ran out needs a larger one
    /// first; see [`SessionRun::set_budget`]. A run that is still going is left
    /// alone.
    ///
    /// # Errors
    ///
    /// [`Error::Session`] when the run is complete. There is nothing to go on
    /// with then, but it can be given more to do; see
    /// [`SessionRun::follow_up`].
    pub fn reopen(&mut self) -> Result<()> {
        let Some(outcome) = &self.terminal else {
            return Ok(());
        };
        if is_done(&outcome.reason) {
            return Err(Error::session(
                "This run is complete, so there is nothing to go on with. Give it more to do \
                 with follow_up.",
            ));
        }
        self.open_again()?;
        self.checkpoint()
    }

    /// Say something more to a run that is over.
    ///
    /// A run that was complete goes round again: the harness starts from its
    /// first phase, with everything said so far and *text* after it, and counts
    /// turns, rounds and results afresh. A run that stopped short goes on as it
    /// does with [`SessionRun::reopen`]. There, and in a run that is still
    /// going, whoever is in the middle of a turn reads *text* next, and everybody
    /// else when their turn comes.
    pub fn follow_up(&mut self, text: impl Into<String>) -> Result<()> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(Error::session("A follow-up has to say something."));
        }
        // With its answer given and only notes left to tidy, a run is done too.
        let done = self.closing.is_some()
            || self
                .terminal
                .as_ref()
                .is_some_and(|outcome| is_done(&outcome.reason) || self.scheduler.is_complete());
        if done {
            // What it says about the world may have changed since.
            self.session.refresh_context()?;
        }
        if self.terminal.is_some() {
            self.open_again()?;
        }
        if done {
            self.scheduler.restart();
            self.closing = None;
            self.active = None;
            self.approval = None;
            self.approved = false;
            self.intent = None;
        } else {
            let open = self.batch.iter_mut().flat_map(BatchState::open);
            for turn in open.chain(&mut self.active) {
                if let Some(state) = &mut turn.state {
                    state.steer(text.clone());
                }
            }
        }
        self.session.conversation.ask(&text);
        self.checkpoint()
    }

    /// Give the run other limits. They count from its beginning, like the ones
    /// they replace.
    pub fn set_budget(&mut self, budget: RunBudget) -> Result<()> {
        self.usage.set_budget(budget.clone())?;
        self.options.budget = budget;
        Ok(())
    }

    fn open_again(&mut self) -> Result<()> {
        if let Err(error) = self.session.open_memories() {
            let _ = self.close();
            return Err(error);
        }
        self.control.clear();
        self.usage.unblock();
        self.sink_failed = false;
        self.terminal = None;
        self.started = false;
        // A turn that was given up as too long is shortened once more, or going
        // on would only buy the same refusal.
        if let Some(active) = self.active.as_mut().filter(|active| active.refusals > 0) {
            active.needs_fit = true;
        }
        Ok(())
    }

    /// Hold a *saved* run against this one's setup.
    ///
    /// Returns whether the turns that were open have to start over, which is so
    /// only for a host that asked to adapt.
    pub(super) fn compare_setups(&self, saved: &mut RuntimeSnapshot) -> Result<bool> {
        let changed = |field: &str| saved.contract[field] != self.contract[field];
        // The answer was given to a request under other permissions.
        let ask_again = changed("access");
        let outdated = OPEN_TURN.into_iter().any(changed);
        let differences = differences(&saved.contract, &self.contract);
        if ask_again {
            saved.approved = false;
        }
        if differences.is_empty() {
            return Ok(false);
        }
        let differences = differences.join(", ");
        if !self.options.adapt {
            return Err(Error::session(format!(
                "The saved run had another setup. What differs: {differences}. Register the \
                 same agents, providers, tools, gameplan, options and binding_version to go on \
                 as that run, or set the adapt option to go on under this setup."
            )));
        }
        if saved.contract["mode"] != self.contract["mode"] {
            return Err(Error::session(
                "The saved run was driven another way: a host_driven run cannot go on as an \
                 automatic one, nor the other way round.",
            ));
        }
        if let Some(intent) = saved.intent.as_ref().filter(|_| outdated) {
            return Err(Error::session(format!(
                "The saved run was interrupted while {} ran, and nobody knows what became of \
                 it. It can only go on under the setup it had, where that can be settled. What \
                 differs: {differences}.",
                intent.call.name
            )));
        }
        Ok(outdated)
    }

    /// Drop the turns that were written for another setup, to have them taken
    /// again under this one. Replies that were complete are kept.
    pub(super) fn drop_open_turns(&mut self) -> Result<()> {
        self.approval = None;
        self.approved = false;
        let answered = |turn: &mut ActiveTurn| {
            let state = turn.state.as_ref();
            state.is_some_and(AgentTurn::is_complete)
        };
        let mut dropped: Vec<ActiveTurn> = Vec::new();
        dropped.extend(self.active.take_if(|turn| !answered(turn)));
        dropped.extend(self.batch.iter().flat_map(BatchState::unfinished));
        self.settle_ready()?;
        for turn in dropped {
            self.session.emit_system(&format!(
                "The turn {} was in the middle of starts over, because the session was set up \
                 differently when it began.",
                turn.agent
            ))?;
            // The conversation says nothing of what a turn does in private, and
            // an agent that starts over should not do it all a second time.
            let made = turn
                .state
                .map(|state| state.calls_made())
                .unwrap_or_default();
            if made.is_empty() {
                continue;
            }
            let lines: Vec<String> = made[made.len().saturating_sub(RECOUNTED)..]
                .iter()
                .map(|call| {
                    let arguments =
                        crate::pyfmt::json_dumps(&Value::Object(call.arguments.clone()));
                    format!("- {} {}", call.name, clip(arguments, 200))
                })
                .collect();
            self.session.conversation.directive(format!(
                "{} was cut off in the middle of a turn and takes it again from the start. These \
                 calls had been made by then, and whatever they changed is still changed:\n{}",
                turn.agent,
                lines.join("\n")
            ));
        }
        self.checkpoint()
    }
}

/// Whether a run that ended for *reason* did all it was going to.
fn is_done(reason: &RunReason) -> bool {
    matches!(reason, RunReason::Completed | RunReason::InvalidResult)
}

/// What a run saved with one setup would find different under another, in words
/// for whoever has to put it right.
fn differences(saved: &Value, current: &Value) -> Vec<String> {
    let mut found = Vec::new();
    let mut follows = Vec::new();
    for (field, now) in current.as_object().into_iter().flatten() {
        let was = &saved[field.as_str()];
        if was == now || ANEW.contains(&field.as_str()) {
            continue;
        }
        match field.as_str() {
            "agents" => found.extend(agent_differences(was, now)),
            // Written from the other parts, so they differ when those do.
            "prompts" | "orchestrator_prompt" => follows.push(field.replace('_', " ")),
            _ => found.push(field.replace('_', " ")),
        }
    }
    if found.is_empty() {
        follows
    } else {
        found
    }
}

fn agent_differences(saved: &Value, current: &Value) -> Vec<String> {
    let agents = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let (saved, current) = (agents(saved), agents(current));
    let mut found = Vec::new();
    for now in &current {
        let name = now["name"].as_str().unwrap_or_default();
        let Some(was) = saved.iter().find(|agent| agent["name"] == now["name"]) else {
            found.push(format!("the agent {name}"));
            continue;
        };
        for (field, value) in now.as_object().into_iter().flatten() {
            if was[field.as_str()] != *value {
                found.push(format!("the {} of {name}", field.replace('_', " ")));
            }
        }
    }
    if found.is_empty() {
        found.push("the order of the agents".to_string());
    }
    found
}
