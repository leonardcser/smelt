-- `smelt.document.file`, over the host's inline and background readers.

local internal = __smelt_internal

--- Read a file for previewing. Returns a file handle, or `nil, err` where
--- `err` is `"binary"` for binary files and `"not a file"` for directories and
--- other special files. Only rows a window shows are built; their syntax
--- colours are parsed on a background thread from a nearby point, so a deep
--- line costs the same as the first. With `opts.browse`, a call inside a task
--- (`smelt.spawn`) also reads the file off the main thread.
---@type fun(path: string, opts?: smelt.document.FileOpts): smelt.document.File?, string?
function smelt.document.file(path, opts)
  if opts and opts.browse then
    return internal.task.off_thread(internal.document.__file, internal.document.__start_file, path, opts)
  end
  local file = internal.document.__file(path, opts)
  return file.value, file.err
end
internal.remote.home("document.file", "stays")
