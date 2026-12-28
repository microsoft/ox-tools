-- Headless Neovim client test for the spellotron language server.
--
-- Run with `nvim -l test.lua <project-dir> <spellotron-binary>`. It exercises the exact recipe
-- printed in crates/cargo-spellotron/docs/EDITORS.md under "Neovim": a FileType autocommand that
-- calls `vim.lsp.start` with `cmd = { spellotron, "lsp" }`. The assertions are made through the
-- built-in client's public API — `vim.diagnostic.get`, `vim.lsp.buf_request_sync`,
-- `vim.lsp.util.apply_workspace_edit` — so a passing run means a real Neovim spoke to the real
-- binary and got diagnostics and working quick fixes, not that the protocol was mocked.

local args = _G.arg
local project = assert(args[1], "usage: nvim -l test.lua <project-dir> <spellotron-binary>")
local binary = assert(args[2], "usage: nvim -l test.lua <project-dir> <spellotron-binary>")

local function fail(message)
  io.stderr:write("NEOVIM TEST FAILED: " .. message .. "\n")
  -- A log often explains an attach that never happened; surface it before giving up.
  local log = vim.lsp.get_log_path()
  local handle = io.open(log, "r")
  if handle then
    io.stderr:write("--- lsp log tail ---\n")
    local lines = {}
    for line in handle:lines() do
      lines[#lines + 1] = line
    end
    handle:close()
    for i = math.max(1, #lines - 40), #lines do
      io.stderr:write(lines[i] .. "\n")
    end
  end
  os.exit(1)
end

local function wait(timeout, predicate, what)
  if not vim.wait(timeout, predicate, 25) then
    fail("timed out waiting for " .. what)
  end
end

local file = project .. "/src.rs"

-- The recipe verbatim: one autocommand that starts the server for the languages it names, rooted at
-- the project so the configuration file and its word lists are found.
vim.api.nvim_create_autocmd("FileType", {
  pattern = { "rust", "markdown", "toml" },
  callback = function(a)
    vim.lsp.start({
      name = "spellotron",
      cmd = { binary, "lsp" },
      root_dir = vim.fs.root(a.buf, { "spellotron.toml", "Cargo.toml", ".git" }) or project,
    }, { bufnr = a.buf })
  end,
})

-- Opening the file is what a person does; the FileType autocommand does the rest.
vim.cmd.edit(vim.fn.fnameescape(file))
local buf = vim.api.nvim_get_current_buf()
if vim.bo[buf].filetype ~= "rust" then
  vim.bo[buf].filetype = "rust"
end

wait(15000, function()
  return #vim.lsp.get_clients({ bufnr = buf, name = "spellotron" }) > 0
end, "the spellotron client to attach")

local clients = vim.lsp.get_clients({ bufnr = buf, name = "spellotron" })
local client = clients[1]

-- The recipes promise code actions, so the server must advertise the capability the same way the
-- editor discovers it.
if not client.server_capabilities.codeActionProvider then
  fail("the server did not advertise codeActionProvider")
end

wait(15000, function()
  return #vim.diagnostic.get(buf) > 0
end, "diagnostics to be published")

local diagnostics = vim.diagnostic.get(buf)
if #diagnostics ~= 1 then
  fail("expected exactly one diagnostic, got " .. #diagnostics)
end

local diagnostic = diagnostics[1]
if not diagnostic.message:find("wrold") then
  fail("diagnostic did not mention the misspelling: " .. diagnostic.message)
end

-- Severity is deliberately information: a misspelling must not sit with type errors. The server
-- sends LSP severity 3, which the client maps to vim.diagnostic.severity.INFO.
if diagnostic.severity ~= vim.diagnostic.severity.INFO then
  fail("expected INFO severity, got " .. tostring(diagnostic.severity))
end

-- `wrold` starts at column 8 (1-based) on the first line; the diagnostic is 0-based.
if diagnostic.lnum ~= 0 or diagnostic.col ~= 7 then
  fail(("diagnostic at the wrong place: line %d col %d"):format(diagnostic.lnum, diagnostic.col))
end

-- Ask for the code actions exactly where the diagnostic is, the way `vim.lsp.buf.code_action()`
-- would, and read them back synchronously.
local range = {
  start = { line = diagnostic.lnum, character = diagnostic.col },
  ["end"] = { line = diagnostic.end_lnum or diagnostic.lnum, character = diagnostic.end_col or diagnostic.col },
}

-- The client keeps the server's original LSP diagnostic under user_data, which is exactly what the
-- codeAction context wants; reconstructing it by hand would be a second, drifting copy.
local lsp_diagnostic = diagnostic.user_data and diagnostic.user_data.lsp or nil

local params = {
  textDocument = vim.lsp.util.make_text_document_params(buf),
  range = range,
  context = {
    diagnostics = lsp_diagnostic and { lsp_diagnostic } or {},
  },
}

local responses = vim.lsp.buf_request_sync(buf, "textDocument/codeAction", params, 10000)
if not responses then
  fail("the code action request timed out")
end

local titles = {}
local replace_action
for _, response in pairs(responses) do
  for _, action in ipairs(response.result or {}) do
    titles[#titles + 1] = action.title
    if action.title == "Replace with the known correction `world`" then
      replace_action = action
    end
  end
end

local function has(title)
  for _, t in ipairs(titles) do
    if t == title then
      return true
    end
  end
  return false
end

if not replace_action then
  fail("no replacement quick fix; offered: " .. table.concat(titles, " | "))
end
if not has("Add `wrold` to the project word list") then
  fail("no project word-list quick fix; offered: " .. table.concat(titles, " | "))
end
if not has("Add `wrold` to my personal word list") then
  fail("no personal word-list quick fix; offered: " .. table.concat(titles, " | "))
end

-- Applying the replacement is what makes the fix real: the buffer has to end up spelling the word
-- correctly, and the diagnostic has to go away.
if replace_action.edit then
  vim.lsp.util.apply_workspace_edit(replace_action.edit, client.offset_encoding or "utf-16")
end

local line = vim.api.nvim_buf_get_lines(buf, 0, 1, false)[1]
if line ~= "// the world" then
  fail("applying the fix did not correct the line: " .. tostring(line))
end

-- The server rechecks the changed buffer; the underline for the corrected word must disappear.
vim.lsp.buf_notify(buf, "textDocument/didChange", {
  textDocument = { uri = params.textDocument.uri, version = vim.lsp.util.buf_versions[buf] or 2 },
  contentChanges = { { text = table.concat(vim.api.nvim_buf_get_lines(buf, 0, -1, false), "\n") .. "\n" } },
})

wait(10000, function()
  return #vim.diagnostic.get(buf) == 0
end, "the corrected buffer to be clean")

print("NEOVIM TEST PASSED: diagnostics, three quick fixes, and an applied replacement")
os.exit(0)
