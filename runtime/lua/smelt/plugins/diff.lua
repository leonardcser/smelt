-- /diff and `smelt diff`: a Git status, branch review and history viewer.
-- This file registers its keys and commands; `smelt.diff_viewer` is the viewer.

local viewer = require("smelt.diff_viewer.viewer")

smelt.keymap.scope("diff", {
  description = "/diff viewer",
  actions = {
    status       = "Show the working tree status",
    branch       = "Show the branch against its base",
    history      = "Show commit history",
    switch_pane  = "Switch between the file list and the diff",
    close        = "Close the viewer",
    refresh      = "Reload the view",
    source       = "Open source in the working tree",
    stage        = "Stage the selected files, or the selected hunks of the patch",
    unstage      = "Unstage the selected files, or the selected hunks of the patch",
    toggle_stage = "Stage or unstage the selected files or hunks",
    discard      = "Discard changes to the selected files or hunks",
    commit       = "Commit the staged changes",
    amend        = "Amend the last commit",
    push         = "Push the branch",
    pull         = "Pull with rebase",
    fetch        = "Fetch and prune",
    copy         = "Copy the paths or commit ids of the selected rows",
    commits      = "Go back to the commit list",
    next_repo    = "Show the next repository",
    prev_repo    = "Show the previous repository",
    next_view    = "Show the next view",
    prev_view    = "Show the previous view",
    revision     = "Show a commit or revision",
    base         = "Change the comparison base",
    next_file    = "Show the next file",
    prev_file    = "Show the previous file",
    next_hunk    = "Jump to the next hunk",
    prev_hunk    = "Jump to the previous hunk",
  },
  -- Letter keys are Normal-mode defaults, so they stay out of the text input.
  keys = {
    { "",  "<M-1>",   "status"       },
    { "",  "<M-2>",   "branch"       },
    { "",  "<M-3>",   "history"      },
    { "",  "<M-w>",   "switch_pane"  },
    { "",  "<C-c>",   "close"        },
    { "",  "<Esc>",   "close"        },
    { "n", "q",       "close"        },
    { "n", "r",       "refresh"      },
    { "n", "o",       "source"       },
    { "n", "s",       "stage"        },
    { "n", "u",       "unstage"      },
    { "n", "-",       "toggle_stage" },
    { "n", "X",       "discard"      },
    { "v", "s",       "stage"        },
    { "v", "u",       "unstage"      },
    { "v", "-",       "toggle_stage" },
    { "v", "X",       "discard"      },
    { "n", "c",       "commit"       },
    { "n", "C",       "amend"        },
    { "n", "p",       "push"         },
    { "n", "P",       "pull"         },
    { "n", "F",       "fetch"        },
    { "n", "Y",       "copy"         },
    { "n", "<BS>",    "commits"      },
    { "n", "<M-j>",   "next_repo"    },
    { "n", "<M-k>",   "prev_repo"    },
    { "n", "<Tab>",   "next_view"    },
    { "n", "<S-Tab>", "prev_view"    },
    { "n", "<M-r>",   "revision"     },
    { "n", "<M-b>",   "base"         },
    { "n", "<C-j>",   "next_file"    },
    { "n", "<C-k>",   "prev_file"    },
    { "n", "]",       "next_file"    },
    { "n", "[",       "prev_file"    },
    { "n", "}",       "next_hunk"    },
    { "n", "{",       "prev_hunk"    },
  },
})

smelt.keymap.scope("diff.files", {
  description = "/diff file list",
  actions = {
    open     = "Open the selected row, or toggle the folder",
    collapse = "Collapse the folder, or select its parent",
    expand   = "Expand the folder, or open the file",
  },
  keys = {
    { "", "<CR>",    "open"     },
    { "", "<Space>", "open"     },
    { "", "h",       "collapse" },
    { "", "<Left>",  "collapse" },
    { "", "l",       "expand"   },
    { "", "<Right>", "expand"   },
  },
})

smelt.keymap.scope("diff.preview", {
  description = "/diff patch view",
  actions = {
    fold      = "Fold or unfold the hunk or file under the cursor",
    pan_left  = "Scroll the patch left",
    pan_right = "Scroll the patch right",
  },
  keys = {
    { "n", "<CR>",      "fold"      },
    { "n", "H",         "pan_left"  },
    { "n", "L",         "pan_right" },
    { "",  "<S-Left>",  "pan_left"  },
    { "",  "<S-Right>", "pan_right" },
  },
})

local SPEC = require("smelt.subcommands.diff")

-- The options of `viewer.open` from the arguments `SPEC` reads, or nil and why
-- they do not go together.
local function options(args, flags, rest)
  if #args > 1 then return nil, "takes one revision or range" end
  local branch = flags.branch or flags.base ~= nil
  if flags.history and branch then return nil, "--history and --branch do not go together" end
  local o = { paths = rest }
  local target = args[1]
  local from, to = (target or ""):match("^(.-)%.%.%.?(.*)$")
  if from then
    if flags.history or branch then return nil, "a range takes no --branch, --base or --history" end
    o.view, o.base, o.head = "branch", from ~= "" and from or nil, to ~= "" and to or nil
  elseif target then
    if branch then return nil, "a revision takes no --branch or --base" end
    o.view, o.revision = "history", target
  elseif branch then
    o.view, o.base = "branch", flags.base
  elseif flags.history then
    o.view = "history"
  end
  return o
end

smelt.cmd.register("diff", function(ctx)
  local args, flags, rest = ctx.args, ctx.flags, ctx.rest
  local o, err = options(args, flags, rest)
  if not o then return smelt.notify.error("/diff: " .. err) end
  o.repositories = {}
  for _, project in ipairs(smelt.workspace.projects()) do
    if project.git then o.repositories[#o.repositories + 1] = project end
  end
  viewer.open(o)
end, { description = "review status, branch commits, history, or one revision", spec = SPEC, complete = { rest = "path" }, busy = "run" })

smelt.cli.on_command("diff", function(args, flags, rest)
  local o, err = options(args, flags, rest)
  if not o then return smelt.quit({ code = 1, message = "smelt diff: " .. err }) end
  o.standalone = true
  viewer.open(o)
end)

return { open = viewer.open }
