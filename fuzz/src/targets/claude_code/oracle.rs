use super::*;
impl Sim {
    pub(super) fn check_settled(&self) {
        let owed = self
            .peer
            .as_ref()
            .filter(|peer| peer.alive())
            .map(Peer::outstanding)
            .unwrap_or_default();
        assert!(
        self.active.is_none(),
        "turn {:?} never ended once Claude Code and the user answered everything (Claude Code still owes {owed:?})",
        self.active
    );
        for turn in &self.turns {
            assert!(turn.outcome.is_some(), "turn {} never ended", turn.id);
            assert!(
                !(turn.cancelled && turn.outcome == Some(Outcome::Complete)),
                "cancelled turn {} completed",
                turn.id
            );
        }
        assert!(
            self.pending.is_empty(),
            "the host still owes {} answers",
            self.pending.len()
        );
        assert!(
            owed.is_empty(),
            "the session never settled: Claude Code owes {owed:?}"
        );
        if let Some((active, working)) = self.state {
            assert!(
                !(active && working),
                "the session reports work after Claude Code finished it all"
            );
        }
        assert!(
            self.held_notes.is_empty(),
            "notes still wait to join history: {:?}",
            self.held_notes
        );
        for (invocation, tool) in &self.tools {
            let interrupted = tool.turn.is_some_and(|turn| {
                self.turns.iter().any(|t| {
                    t.id == turn && matches!(t.outcome, Some(Outcome::Interrupted | Outcome::Error))
                })
            });
            assert!(
                tool.finished || interrupted,
                "tool {invocation:?} started but never finished"
            );
        }
        self.check_history();
    }

    /// Inputs join history at most once, and exactly once when they must.
    fn check_history(&self) {
        let history = serde_json::to_string(&self.history).expect("serialize history");
        let count = |marker: &str| history.matches(marker).count();
        for turn in &self.turns {
            if let Some(marker) = &turn.marker {
                let sent = self.written.contains_key(marker);
                assert_eq!(
                count(marker),
                usize::from(sent),
                "the prompt of turn {} ({marker}) joined history {} times, sent to Claude Code: {sent}",
                turn.id,
                count(marker)
            );
            }
        }
        for steer in &self.steers {
            let committed = steer.answer == Some(SteerAnswer::Steered);
            assert_eq!(
                count(&steer.marker),
                usize::from(committed),
                "steer {} joined history {} times, answered {:?}",
                steer.marker,
                count(&steer.marker),
                steer.answer
            );
        }
        let committed: Vec<SteerId> = self
            .echoed
            .iter()
            .copied()
            .filter(|id| self.committed.contains(id))
            .collect();
        assert_eq!(
            committed, self.committed,
            "steers committed in another order than Claude Code took them"
        );
        for marker in &self.forbidden {
            assert_eq!(
                count(marker),
                0,
                "{marker}, which Claude Code dropped, joined history"
            );
        }
        for expected in &self.expected {
            assert_eq!(
                count(&expected.marker),
                1,
                "{:?} {} joined history {} times",
                expected.kind,
                expected.marker,
                count(&expected.marker)
            );
        }
        let compactions = self
            .history
            .iter()
            .filter(|item| matches!(item.as_note(), Some(HistoryNote::Compaction { .. })))
            .count();
        assert_eq!(
            compactions, self.compactions,
            "Claude Code compacted {} times, history records {compactions}",
            self.compactions
        );
    }
}
