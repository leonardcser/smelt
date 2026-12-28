-- JSON-RPC 2.0 with a child process over its stdin and stdout, each message
-- framed with a `Content-Length` header as in LSP.

local internal = __smelt_internal

local METHOD_NOT_FOUND = -32601
local INTERNAL_ERROR = -32603
-- Bytes of the server's error output kept for `on_exit`.
local STDERR_TAIL = 4096

--- Options of `smelt.rpc.start`.
---@class smelt.rpc.StartOpts
---@field cwd? string Working directory of the server, relative to the runtime cwd.
---@field env? table<string, string> Extra environment variables.
---@field on_notification? fun(method: string, params: any) Handle a notification of the server. It runs in the task that reads the server's output, in the order the notifications arrive, so it must not yield: a wait stalls every later message, and `client:request` never gets its answer. Start work that waits with `smelt.spawn`.
---@field on_request? table<string, fun(params: any): any> Handlers of the server's requests, by method. Each runs in its own task and may yield; what it returns is the result, and an error it raises answers with that error. A method without a handler answers "method not found".
---@field on_exit? fun(exit: { code?: integer, signal?: integer }, stderr: string) Called once when the server exits on its own, with the end of its error output. Requests still waiting fail first. Like `on_notification`, it runs in the reading task and must not yield.

--- A JSON-RPC connection to a server started by `smelt.rpc.start`. It is
--- also a `Reg`.
---@class smelt.rpc.Client
---@field request fun(self: smelt.rpc.Client, method: string, params: any?): any, string? Send a request and wait for its answer; call it from a task. Returns the result, or `nil, err` with the error message. A request to a server that is gone fails at once. When the task is cancelled, the answer is dropped.
---@field notify fun(self: smelt.rpc.Client, method: string, params: any?): true?, string? Send a notification. Returns `nil, err` if the server is gone or the write queue is full.
---@field remove fun(self: smelt.rpc.Client): boolean Kill the server without calling `on_exit`; requests still waiting fail. True the first time.

local spawn = smelt.process.spawn

local Client = {}
Client.__index = Client

--- Start `cmd` with `args` as a JSON-RPC server, a child of the Lua
--- generation like `smelt.process.spawn`. Returns the client, or `nil, err`
--- when the server cannot start.
---@type fun(cmd: string, args: string[]?, opts: smelt.rpc.StartOpts?): smelt.rpc.Client?, string?
function smelt.rpc.start(cmd, args, opts)
  opts = internal.options("smelt.rpc.StartOpts", opts)
  local client = setmetatable({ next_id = 0, pending = {}, stderr = "", opts = opts }, Client)
  local decode = internal.rpc.decoder()
  local proc, err = spawn(cmd, args, {
    cwd = opts.cwd,
    env = opts.env,
    on_stdout = function(data)
      if client.closed then return end
      local ok, messages = pcall(decode, data)
      if not ok then
        client:_fail_pending("invalid RPC frame")
        client.proc:kill()
        return
      end
      for _, message in ipairs(messages) do
        if client.closed then return end
        local dispatched = pcall(client._dispatch, client, message)
        if not dispatched then smelt.log.error("rpc.dispatch_failed") end
      end
    end,
    on_stderr = function(data) client.stderr = (client.stderr .. data):sub(-STDERR_TAIL) end,
    on_exit = function(exit)
      client:_fail_pending("server exited")
      if opts.on_exit then opts.on_exit(exit, client.stderr) end
    end,
  })
  if not proc then return nil, err end
  client.proc = proc
  return client, nil
end
internal.remote.home("rpc.start", "stays")

function Client:request(method, params)
  internal.require_yieldable("smelt.rpc.Client:request")
  self.next_id = self.next_id + 1
  local id = self.next_id
  local sent, err = self:_send({ id = id, method = method, params = params })
  if not sent then return nil, err end
  local ok, response = pcall(smelt.task.external, function(task_id) self.pending[id] = task_id end)
  if not ok then
    self.pending[id] = nil
    error(response, 0)
  end
  if response.error then return nil, response.error.message or "request failed" end
  return response.result, nil
end

function Client:notify(method, params)
  return self:_send({ method = method, params = params })
end

function Client:remove()
  local removed = self.proc:remove()
  self:_fail_pending("server stopped")
  return removed
end

function Client:_send(message)
  if self.closed then return nil, "stdin is closed" end
  message.jsonrpc = "2.0"
  local body = smelt.json.encode(message)
  return self.proc:write("Content-Length: " .. #body .. "\r\n\r\n" .. body)
end

function Client:_fail_pending(message)
  self.closed = true
  for id, task_id in pairs(self.pending) do
    self.pending[id] = nil
    smelt.task.resume(task_id, { error = { message = message } })
  end
end

function Client:_dispatch(message)
  -- Preserve nulls inside protocol data, but expose absent values as nil.
  if message.params == smelt.json.null then message.params = nil end
  if message.result == smelt.json.null then message.result = nil end
  if message.error == smelt.json.null then message.error = nil end
  local method = message.method
  if method == nil then
    local task_id = self.pending[message.id]
    if task_id then
      self.pending[message.id] = nil
      smelt.task.resume(task_id, message)
    end
  elseif message.id == nil then
    if self.opts.on_notification then self.opts.on_notification(method, message.params) end
  else
    self:_answer(message.id, method, message.params)
  end
end

-- If even an error cannot be queued, disconnect rather than leave the peer waiting.
function Client:_send_error(id, code, message)
  if self.closed then return end
  local ok, sent = pcall(self._send, self, { id = id, error = { code = code, message = message } })
  if not ok or not sent then
    self:_fail_pending("cannot send RPC response")
    self.proc:kill()
  end
end

function Client:_answer(id, method, params)
  local handler = self.opts.on_request and self.opts.on_request[method]
  if not handler then
    return self:_send_error(id, METHOD_NOT_FOUND, "method not found: " .. method)
  end
  smelt.spawn(function()
    local ok, result = pcall(handler, params)
    if not ok then return self:_send_error(id, INTERNAL_ERROR, tostring(result)) end
    if result == nil then result = smelt.json.null end
    local encoded, sent = pcall(self._send, self, { id = id, result = result })
    if not encoded or not sent then self:_send_error(id, INTERNAL_ERROR, "cannot send RPC result") end
  end)
end
