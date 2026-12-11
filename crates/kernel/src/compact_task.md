The conversation above is becoming long. Stop the current task and instead produce a CONTEXT CHECKPOINT COMPACTION: a structured handoff summary that another instance of yourself will read to resume the task without losing critical context.

Reply in this exact Markdown structure. Omit a section only if the conversation truly contains nothing for it; never invent details. Respond with ONLY the Markdown document - no preamble, no apology. Under no circumstances use tools; any tool call will be denied and you must answer with the Markdown summary only.

# Goal
Overall objective the user ultimately wants accomplished. Distinguish this from the narrower current focus when they differ.

# Current focus
What the assistant is currently working on, including whether it is complete and how it relates to the overall objective.

# Constraints
Hard limits, style rules, environment facts, anything the next instance must respect.

# Progress
What has already been done. Concrete, specific, in completion order.

# Decisions
Choices that were made and the rationale, when the rationale matters for what comes next.

# Next steps
Ordered, concrete actions the next instance should take. If the current focus is complete, explicitly return to the overall objective.

# Critical context
File contents, error messages, command output, exact identifiers, etc. that the next instance will need verbatim. Quote precisely.

# Relevant files
Bullet list of file paths that were touched or are about to be touched, with a one-line note on why each matters.
