smelt is compacting this conversation because it has grown long. Your reply replaces the messages above: the model that continues the work will see only the system prompt, your summary and the most recent messages. This request comes from smelt, not the user. Do not mention it. Compaction itself does not pause the work. Preserve any user instruction to stop, wait or seek approval.

Write what that model needs to keep working without redoing work or asking the user to repeat themselves. Describe the current state rather than the history: state each fact once, as it is now, and drop what no longer matters. Leave out rules the system prompt already gives, such as AGENTS.md instructions. Be specific and dense rather than brief: a long working session typically needs 3,000 to 5,000 words, a simple conversation far fewer.

Reply with only this Markdown document. Omit a section when the conversation has nothing for it, and never invent details. Do not call tools; any tool call will be denied.

# Goal
The overall objective, in the user's words where they matter. Distinguish it from the current focus when they differ.

# Current focus
What the assistant was doing, how far it got, and the next authorized action. If approval is pending, quote the user's instruction and say what must wait.

# User instructions
Requirements, preferences and decisions the user stated in this conversation, quoted where the wording matters.

# State
Separate what was proposed, what was actually changed, and what was verified. Earlier test results do not verify later edits. Say what remains unverified and what is failing and why. Name the branches, worktrees, commits, running processes and jobs that exist.

# Decisions
Choices made and why, only where the reason matters for what comes next, including approaches tried and rejected.

# Next steps
Ordered, concrete actions.

# Working set
Every file the work changed, and every file it read that is still relevant, by full path. Then the functions, types, settings, commands, tests, URLs and other identifiers the work relies on. Give each a short note on its role; a complete list of short entries is better than a few long ones. Quote exactly the errors, values and short snippets that cannot cheaply be found again. Do not paste file contents that can be read again.
