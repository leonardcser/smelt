-- Commits and remotes in /diff: commit, amend, push, pull and fetch, each a
-- worker job that changes refs. A job reads the repository when it runs, so
-- it sees what the jobs before it did.

local util = require("smelt.diff_viewer.util")

-- Git must never wait on a terminal or an editor it does not own.
local GIT_ENV = { GIT_TERMINAL_PROMPT = "0", GIT_EDITOR = "true" }

local M = {}

local function git(cwd, args)
  local result, err = smelt.process.run("git", args, { cwd = cwd, env = GIT_ENV, timeout_ms = 300000 })
  if not result then return nil, err end
  if result.timed_out then return nil, "git " .. args[1] .. " timed out" end
  if result.exit_code ~= 0 then return nil, result.stderr ~= "" and result.stderr or result.stdout end
  return result
end

-- Where a branch without an upstream goes.
local function push_remote(cwd)
  local repo, err = smelt.git.repo({ cwd = cwd })
  if not repo then return nil, err end
  if repo.remote then return repo.remote end
  return nil, #repo.remotes == 0 and "no remote to push to" or "several remotes: set remote.pushDefault"
end

-- A job that runs `git <args>` and says `done` once it succeeds.
local function command(viewer, label, verb, done, args)
  return { label = label, verb = verb, refs = true, run = function()
    local ok, err = git(viewer.cwd, args)
    if not ok then return nil, err end
    viewer:flash(done, "success")
    return true
  end }
end

function M.pull(viewer)
  return command(viewer, "pulling", "pull", "pulled", { "pull", "--rebase" })
end

function M.fetch(viewer)
  return command(viewer, "fetching", "fetch", "fetched", { "fetch", "--prune" })
end

-- Run `git commit` where it can open an editor: on a page that stays open
-- only when it fails, or on the terminal where windows cannot run programs.
-- Git's editor, template and hooks work as they do outside smelt.
local function run_commit(cwd, args)
  local argv = { "git", "commit", table.unpack(args) }
  if smelt.os.platform() == "windows" then return smelt.terminal.run(argv, { cwd = cwd }) end
  local program
  local status = smelt.task.external(function(id)
    program = smelt.program.open(argv, { cwd = cwd, keep = "failed", on_close = function(status)
      smelt.task.resume(id, status or {})
    end })
  end, { interactive = true })
  if status.code == 0 then return true end
  return nil, status.error or program:text()
end

function M.commit(viewer, amend)
  local cwd = viewer.cwd
  return { label = amend and "amending" or "committing", verb = amend and "amend" or "commit", refs = true,
    run = function()
      if amend then
        if not git(cwd, { "rev-parse", "--verify", "--quiet", "HEAD" }) then return nil, "nothing to amend" end
      elseif git(cwd, { "diff", "--cached", "--quiet" }) then
        return nil, "nothing staged"
      end
      local ok, err = run_commit(cwd, { amend and "--amend" or nil })
      if not ok then return nil, err end
      local head = git(cwd, { "log", "-1", "--format=%h %s" })
      viewer:flash(head and util.summary(head.stdout) or "committed", "success")
      return true
    end }
end

-- Push `branch`, setting its upstream on the first push. A rejected push
-- asks how to go on: rebasing keeps the remote commits, forcing drops them.
function M.push(viewer, branch, upstream, force)
  local cwd = viewer.cwd
  local job = { label = force and "force pushing" or "pushing", verb = force and "force push" or "push", refs = true }
  job.run = function()
    local args = { "push" }
    if force then args[#args + 1] = "--force-with-lease" end
    if not upstream then
      local name, err = push_remote(cwd)
      if not name then return nil, err end
      for _, arg in ipairs({ "--set-upstream", name, branch }) do args[#args + 1] = arg end
    end
    local ok, err = git(cwd, args)
    if not ok then
      job.rejected = not force and (err:find("[rejected]", 1, true) or err:find("non-fast-forward", 1, true))
      return nil, err
    end
    viewer:flash(force and "force pushed" or "pushed", "success")
    return true
  end
  job.failed = function(err)
    if not job.rejected then return false end
    viewer:ask("push rejected, remote has new commits", {
      { key = "r", label = "rebase + push", run = function()
        viewer.worker:run(M.pull(viewer))
        viewer.worker:run(M.push(viewer, branch, upstream, false))
      end },
      { key = "f", label = "force", run = function()
        viewer.worker:run(M.push(viewer, branch, upstream, true))
      end },
    })
    return true
  end
  return job
end

return M
