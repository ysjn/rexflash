-- rexflash: capture the text of the focused pane, show it with labels, then copy, paste or open what you pick.
--   hint  labels URLs, paths, hashes, IPs and more (patterns).
--   flash labels whatever you type (search).
-- The pane is captured once, with some scrollback, and shown in a floating terminal over it. The
-- Rust binary next to this file reads the keys itself, so no key mode is needed and Rex shows no
-- key list. The pane is never drawn on. Press the same key again, or Esc, to close it.
--
-- The view starts on the live screen. Rex does not say where you have scrolled the pane, so the
-- overlay cannot start there. Page Up, Page Down, Up, Down, Home and End scroll the captured
-- history, and only the matches on display get labels.
--
-- Rex draws a title bar and a border on every float and has no option to hide them. They shift the
-- content down and cost a row and a column, so the float is never exactly the pane.
--
-- This file returns one function. Call it once from init.lua:
--
--   local rexflash = dofile("/opt/homebrew/share/rexflash/rexflash.lua")
--   rexflash {
--       hint_key = "ctrl+p>y",           -- optional: binds the hint action to this key
--       flash_key = "ctrl+p>/",          -- optional: binds the flash action to this key
--       -- Every other key goes to the binary. src/config.rs lists them and their defaults.
--       -- An unknown key is an error that shows when you use rexflash.
--       shift_action = ":paste:",        -- ":copy:", ":paste:", ":open:", "" (copy only) or a shell
--       ctrl_action = ":open:",          -- command that reads the match on stdin ($MODIFIER, $HINT)
--       patterns = { "url", "path" },    -- built-in patterns to use (default: all but "digit")
--       extra = { "ticket (?P<match>[A-Z]+-\\d+)" },  -- your own regexes
--       alphabet = "asdfghjkl",          -- label letters, most important first
--       hint_position = "left",          -- "left" or "right" end of a match
--       hint_style = "1;38;5;0;48;5;12", -- SGR codes
--       highlight_style = "1;38;5;12",
--       dim = false,                     -- true dims the text that is not a match
--       scrollback = 2000,               -- rows of history to capture above the screen (0 = none)
--       bin = "/path/to/rexflash",       -- optional: the binary to run (default: the one Homebrew installed)
--       nvim = "/path/to/nvim",          -- optional: Open recognized source files in a Neovim pane
--       theme = { foreground = "#c0caf5", background = "#1a1b26" }, -- optional: theme of the float
--   }

-- Homebrew rewrites this line to the absolute path of the installed binary. A Rex layer can start
-- with a short PATH, so a bare name works only when the binary is on that PATH.
local DEFAULT_BIN = "rexflash"
local TERMINAL = "com.superlogical.terminal"
local LABEL = "rexflash"

-- Options that Lua reads itself. All others go to the binary.
local LUA_OPTIONS = { hint_key = true, flash_key = true, bin = true, theme = true }

-- Working directory of a terminal block, as a plain path, or nil. The terminal reports it as a
-- percent-encoded file://host/path URL when the shell sends OSC 7.
local function cwd_of(block_id)
    local pwd = rex.block.call(TERMINAL, "pwd", { block_id = block_id })
    if not (pwd and pwd.pwd) then return nil end
    return (pwd.pwd:gsub("^file://[^/]*", ""):gsub("%%(%x%x)", function(h) return string.char(tonumber(h, 16)) end))
end

local FULL_FIRST = 64 * 1024
local FULL_LIMIT = 384 * 1024
local ACTIVE_LIMIT = 983040

local function write_capture(content)
    local ok_tmp, path = pcall(os.tmpname)
    if not ok_tmp or type(path) ~= "string" or path == "" then return nil end
    local fh = io.open(path, "wb")
    if not fh then
        pcall(os.remove, path)
        return nil
    end
    local wrote = fh:write(content)
    local closed = fh:close()
    if wrote and closed then return path end
    pcall(os.remove, path)
    return nil
end

-- Two-stage RPC prefetch so the Rust overlay renders without spawning the `rex` CLI:
-- 1. Normal panes (<= 384 KiB): fetch full history in 1-2 RPCs (exact OSC 8 / wrap context, no background CLI).
-- 2. Huge scrollback (> 384 KiB) or scrollback=0: fetch only the active screen for O(1) startup,
--    and let Rust upgrade scrollback in the background when on the primary screen.
local function prefetch(block_id, want_history)
    local ok_sz, sz = pcall(rex.block.call, TERMINAL, "size", { block_id = block_id })
    local cols = ok_sz and type(sz) == "table" and type(sz.columns) == "number" and sz.columns > 0 and sz.columns or nil
    local rows = ok_sz and type(sz) == "table" and type(sz.rows) == "number" and sz.rows > 0 and sz.rows or nil

    local content, capture_live, no_history = nil, false, not want_history

    if want_history then
        local ok_fmt, fmt = pcall(rex.block.call, TERMINAL, "format", {
            block_id = block_id,
            format = "vt",
            unwrap = true,
            max_bytes = FULL_FIRST,
        })
        if ok_fmt and type(fmt) == "table" and type(fmt.content) == "string" then
            if fmt.id == nil and (fmt.eof == nil or fmt.eof) and (not fmt.total or #fmt.content == fmt.total) then
                content = fmt.content
                no_history = true
            elseif fmt.id ~= nil and type(fmt.total) == "number" and fmt.total <= FULL_LIMIT then
                -- Offsets count raw bytes, while max_bytes counts JSON-encoded bytes.
                local ok_r, rest = pcall(rex.block.call, TERMINAL, "blob_read", {
                    block_id = block_id,
                    id = fmt.id,
                    offset = #fmt.content,
                    max_bytes = FULL_LIMIT - FULL_FIRST,
                })
                if ok_r and type(rest) == "table" and rest.id == fmt.id and rest.eof and type(rest.data) == "string"
                    and (#fmt.content + #rest.data == fmt.total)
                then
                    content = fmt.content .. rest.data
                    no_history = true
                end
            end
        end
    end

    if content == nil then
        local ok_act, act = pcall(rex.block.call, TERMINAL, "format", {
            block_id = block_id,
            format = "vt",
            unwrap = true,
            area = { from = { tag = "active", x = 0, y = 0 } },
            max_bytes = ACTIVE_LIMIT,
        })
        if ok_act and type(act) == "table" and type(act.content) == "string"
            and act.id == nil and (act.eof == nil or act.eof)
        then
            content = act.content
            capture_live = true
            if want_history then
                local ok_m, modes = pcall(rex.block.call, TERMINAL, "modes", { block_id = block_id })
                if ok_m and type(modes) == "table" and modes.screen == "alternate" then
                    no_history = true
                end
            end
        end
    end

    local capture_file = content ~= nil and write_capture(content) or nil
    if capture_file == nil then capture_live = false end
    return cols, rows, capture_file, capture_live, no_history
end

-- Finds the rectangle of a block in a layout tree. The tree is nested tables; a block node has block_id and rect.
local function find_rect(node, block_id)
    if type(node) ~= "table" then return nil end
    if node.block_id == block_id and node.rect then return node.rect end
    for _, child in pairs(node) do
        local rect = find_rect(child, block_id)
        if rect then return rect end
    end
    return nil
end

-- Bounds and overlay identity from one session snapshot.
local function pane_info(ctx)
    local view, err = rex.session.view { session_id = ctx.session_id }
    if view == nil then error(err or "session.view returned no result", 0) end
    for _, window in ipairs(view.windows) do
        for _, layer in ipairs(window.layers) do
            for _, block in ipairs(layer.blocks) do
                if block.block_id == ctx.block_id and block.label == LABEL then return nil, true end
            end
            local r = find_rect(layer.layout, ctx.block_id)
            if r then
                local b = layer.bounds
                if layer.kind ~= "tiled" and b then
                    r = { b[1] + r[1] * b[3], b[2] + r[2] * b[4], r[3] * b[3], r[4] * b[4] }
                end
                local w = math.min(r[3], 1 - r[1])
                local h = math.min(r[4], 1 - r[2])
                return { r[1], r[2], w, h }
            end
        end
    end
    return { 0, 0, 1, 1 }
end

return function(opts)
    opts = opts or {}

    -- The options of the binary, encoded once. An empty Lua table would encode as a JSON list.
    local config = {}
    for key, value in pairs(opts) do
        if not LUA_OPTIONS[key] then config[key] = value end
    end
    local json = "{}"
    if next(config) ~= nil then
        local encoded, jerr = rex.json.encode(config)
        if encoded == nil then error("rexflash: could not encode the options: " .. tostring(jerr), 0) end
        json = encoded
    end

    local function start(mode)
        return function(ctx)
            if not ctx.block_id then error("rexflash: no focused pane", 0) end
            local bounds, is_overlay = pane_info(ctx)
            if is_overlay then
                -- Esc makes the binary leave and refocus the pane.
                local _, werr = rex.block.call(TERMINAL, "write", { block_id = ctx.block_id, data = "\27" })
                if werr ~= nil then error(werr, 0) end
                return
            end
            local argv = { opts.bin or DEFAULT_BIN, mode, "--session", ctx.session_id, "--block", ctx.block_id, "--config", json }
            local cwd = cwd_of(ctx.block_id)
            if cwd then
                table.insert(argv, "--cwd")
                table.insert(argv, cwd)
            end
            local cols, rows, capture_file, capture_live, no_history = prefetch(ctx.block_id, opts.scrollback ~= 0)
            if cols and rows then
                table.insert(argv, "--cols")
                table.insert(argv, tostring(cols))
                table.insert(argv, "--rows")
                table.insert(argv, tostring(rows))
            end
            if capture_file then
                table.insert(argv, "--capture-file")
                table.insert(argv, capture_file)
                if capture_live then table.insert(argv, "--capture-live") end
            end
            if no_history then
                table.insert(argv, "--no-history")
            end
            -- Errors already wait for a key; quick cancellation should close the overlay too.
            local options = {
                command = argv,
                shell = "none",
                exit = { on_completion = true, quick_exit_threshold_ms = 0 },
                theme = opts.theme,
            }
            if cols and rows then
                options.size = { columns = cols, rows = rows }
            end
            local _, err = rex.session.new_layer {
                bounds = bounds,
                focus = true,
                layout = rex.layout.block {
                    flavor = TERMINAL .. ".shell",
                    label = LABEL,
                    options = options,
                },
            }
            if err ~= nil then
                if capture_file then pcall(os.remove, capture_file) end
                error(err, 0)
            end
        end
    end

    rex.action {
        name = "rexflash_hint",
        title = "Rexflash: Hint",
        description = "Label URLs, paths, hashes and IPs in the focused pane, then copy, paste or open one.",
        run = start("hint"),
    }

    rex.action {
        name = "rexflash_flash",
        title = "Rexflash: Flash",
        description = "Type to search the focused pane, then pick a labelled match to copy, paste or open.",
        run = start("flash"),
    }

    if opts.hint_key then rex.bind(opts.hint_key, "rexflash_hint") end
    if opts.flash_key then rex.bind(opts.flash_key, "rexflash_flash") end
end
