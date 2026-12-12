local internal = __smelt_internal
if not internal.ipc then return end

--- Independent project-local endpoint. Close it on unload.
---@class smelt.ipc.Endpoint
---@field id fun(self: smelt.ipc.Endpoint): string Opaque address for this lifetime only.
---@field publish fun(self: smelt.ipc.Endpoint, metadata: string) Advertise up to 8192 bytes of metadata.
---@field list fun(self: smelt.ipc.Endpoint): table<string,string> Yield for other live addresses mapped to metadata.
---@field send fun(self: smelt.ipc.Endpoint, id: string, bytes: string): boolean, string? Queue up to 8192 bytes, or return false and an error.
---@field on_message fun(self: smelt.ipc.Endpoint, handler: fun(from: string, bytes: string)) Install the endpoint's single reader. Messages are handled in order.
---@field close fun(self: smelt.ipc.Endpoint) Stop reading and withdraw the address.
local Endpoint = {}
Endpoint.__index = Endpoint

--- Open a Unix endpoint for this repository (including linked worktrees) or
--- directory outside Git. Call from a tool or `smelt.spawn`. Messages are
--- neither stored nor forwarded to the model automatically.
---@type fun(namespace: string): smelt.ipc.Endpoint
function smelt.ipc.open(namespace)
  local handle = smelt.task.external(function(id) internal.ipc.__open(id, namespace) end)
  return setmetatable({ handle = handle }, Endpoint)
end

function Endpoint:id() return self.handle:id() end
function Endpoint:publish(bytes) self.handle:publish(bytes) end
function Endpoint:send(id, bytes) return self.handle:send(id, bytes) end
function Endpoint:list()
  return smelt.task.external(function(id) self.handle:list(id) end)
end
function Endpoint:on_message(handler)
  assert(not self.reader and type(handler) == 'function', 'expected one IPC handler')
  self.reader = internal.read_stream(
    function(id) self.handle:arm(id) end,
    function(event) handler(event.from, event.bytes) end,
    'ipc.handler_failed', function(event) return { from = event.from } end)
end
function Endpoint:close()
  if self.reader then self.reader:remove() end
  if self.handle then internal.ipc.__close(self.handle) end
  self.handle = nil
end
