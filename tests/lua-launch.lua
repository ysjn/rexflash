-- Run with: luajit tests/lua-launch.lua
local directory = assert(debug.getinfo(1, "S").source:gsub("^@", ""):match("^(.*[/\\])"))
local actions, layers, writes = {}, {}, {}
local focused_label = "source"
local views, pwds, sizes, formats, blobs, modes_calls = 0, 0, 0, 0, 0, 0
local bounds = { 0, 0, 1, 1 }
local kind = "tiled"
local rect = { 0, 0, 1, 1 }
local screen_mode = "primary"
local full_reply = function() return { content = "full-vt\r\n", eof = true } end
local blob_reply = function() return nil end
local active_reply = function() return { content = "active-vt\r\n", eof = true } end
local new_layer_err = nil

local function find_flag(argv, flag)
    for i = 1, #argv do
        if argv[i] == flag then return i, argv[i + 1] end
    end
    return nil, nil
end

local function read_and_remove(path)
    local fh = assert(io.open(path, "rb"))
    local data = fh:read("*a")
    fh:close()
    assert(os.remove(path))
    return data
end

rex = {
    action = function(action) actions[action.name] = action end,
    json = { encode = function(config)
        assert(config.bin == nil, "Launcher-only options must not reach the binary config")
        return "{}"
    end },
    layout = { block = function(block) return { block = block } end },
    block = { call = function(creator, method, args)
        assert(creator == "com.superlogical.terminal" and args.block_id == "source")
        if method == "pwd" then pwds = pwds + 1; return { pwd = "file:///tmp/source%20directory" } end
        if method == "size" then sizes = sizes + 1; return { columns = 122, rows = 40 } end
        if method == "modes" then modes_calls = modes_calls + 1; return { screen = screen_mode } end
        if method == "format" then
            formats = formats + 1
            if args.area then return active_reply(args) end
            return full_reply(args)
        end
        if method == "blob_read" then blobs = blobs + 1; return blob_reply(args) end
        assert(method == "write")
        writes[#writes + 1] = args.data
        return {}
    end },
    session = {
        list_blocks = function() error("The view already contains the focused block label") end,
        view = function() views = views + 1; return { windows = { { layers = { {
            kind = kind, bounds = bounds, layout = { block_id = "source", rect = rect },
            blocks = { { block_id = "source", label = focused_label } },
        } } } } } end,
        new_layer = function(layer)
            if new_layer_err then return nil, new_layer_err end
            layers[#layers + 1] = layer
            return {}
        end,
    },
}

dofile(directory .. "../rexflash.lua") { bin = "/test/rexflash", nvim = "/test/nvim", main_action = ":open:" }
local context = { session_id = "session", block_id = "source" }

-- 1. Stage 1: small pane gets full VT in 1 RPC (no modes, no blob_read, no --capture-live).
for i, mode in ipairs({ "hint", "flash" }) do
    actions["rexflash_" .. mode].run(context)
    assert(views == i and pwds == i and sizes == i and formats == i and blobs == 0 and modes_calls == 0)
    local options = layers[i].layout.block.options
    assert(options.shell == "none", "The binary must bypass shell initialization")
    assert(options.env == nil, "Screen content must never be placed in process env")
    assert(options.exit.on_completion == true and options.exit.quick_exit_threshold_ms == 0)
    assert(options.size.columns == 122 and options.size.rows == 40)
    assert(options.command[1] == "/test/rexflash" and options.command[2] == mode)
    local _, cwd_val = find_flag(options.command, "--cwd")
    assert(cwd_val == "/tmp/source directory")
    local _, cols_val = find_flag(options.command, "--cols")
    local _, rows_val = find_flag(options.command, "--rows")
    assert(cols_val == "122" and rows_val == "40")
    local _, cap_path = find_flag(options.command, "--capture-file")
    assert(read_and_remove(cap_path) == "full-vt\r\n")
    assert(find_flag(options.command, "--capture-live") == nil)
    assert(find_flag(options.command, "--no-history") ~= nil)
end

-- 2. Stage 1 paginated: medium pane (<= 384 KiB) completes via 1 blob_read.
full_reply = function() return { content = "part1-", id = 7, total = 11 } end
blob_reply = function(args)
    assert(args.id == 7 and args.offset == 6)
    return { id = 7, data = "part2", eof = true }
end
actions.rexflash_hint.run(context)
assert(blobs == 1 and modes_calls == 0)
local _, cap_mid = find_flag(layers[#layers].layout.block.options.command, "--capture-file")
assert(read_and_remove(cap_mid) == "part1-part2")
assert(find_flag(layers[#layers].layout.block.options.command, "--capture-live") == nil)

-- 3. Stage 2: huge pane (> 384 KiB) falls back to active-screen prefetch + background history on primary screen.
full_reply = function() return { content = "head", id = 9, total = 512 * 1024 } end
actions.rexflash_hint.run(context)
assert(modes_calls == 1)
local cmd_huge = layers[#layers].layout.block.options.command
local _, cap_huge = find_flag(cmd_huge, "--capture-file")
assert(read_and_remove(cap_huge) == "active-vt\r\n")
assert(find_flag(cmd_huge, "--capture-live") ~= nil)
assert(find_flag(cmd_huge, "--no-history") == nil)

-- 4. Stage 2 on alternate screen sets --no-history so no background capture spawns.
screen_mode = "alternate"
actions.rexflash_hint.run(context)
local cmd_alt = layers[#layers].layout.block.options.command
local _, cap_alt = find_flag(cmd_alt, "--capture-file")
assert(read_and_remove(cap_alt) == "active-vt\r\n")
assert(find_flag(cmd_alt, "--capture-live") ~= nil)
assert(find_flag(cmd_alt, "--no-history") ~= nil)

-- 5. Cancel existing overlay without querying cwd/size/format.
screen_mode = "primary"
full_reply = function() return { content = "full-vt\r\n", eof = true } end
local prev_layers, prev_pwds, prev_formats = #layers, pwds, formats
focused_label = "rexflash"
actions.rexflash_hint.run(context)
assert(#layers == prev_layers and writes[1] == "\27")
assert(pwds == prev_pwds and formats == prev_formats)

-- 6. Floating pane bounds transformation.
focused_label, kind = "source", "floating"
bounds, rect = { 0.1, 0.2, 0.5, 0.6 }, { 0.2, 0.25, 0.5, 0.5 }
actions.rexflash_hint.run(context)
local _, cap_flt = find_flag(layers[#layers].layout.block.options.command, "--capture-file")
read_and_remove(cap_flt)
for i, expected in ipairs({ 0.2, 0.35, 0.25, 0.3 }) do
    assert(math.abs(layers[#layers].bounds[i] - expected) < 1e-10)
end

-- 7. new_layer failure unlinks temporary capture file.
local created_tmp = nil
local orig_tmpname = os.tmpname
os.tmpname = function() created_tmp = orig_tmpname(); return created_tmp end
new_layer_err = "layer failed"
local ok_layer, err_layer = pcall(actions.rexflash_hint.run, context)
os.tmpname = orig_tmpname
new_layer_err = nil
assert(not ok_layer and tostring(err_layer):find("layer failed", 1, true))
assert(created_tmp ~= nil and io.open(created_tmp, "r") == nil, "Temp file must be deleted on new_layer error")

-- 8. Full fallback when format RPC fails: no --capture-file, still launches cleanly.
full_reply = function() error("format unsupported") end
active_reply = function() error("format unsupported") end
actions.rexflash_hint.run(context)
assert(find_flag(layers[#layers].layout.block.options.command, "--capture-file") == nil)

-- 9. scrollback = 0 skips Stage 1 full capture and uses active screen directly.
full_reply = function() error("Stage 1 must be skipped when scrollback == 0") end
active_reply = function() return { content = "live-only\r\n", eof = true } end
dofile(directory .. "../rexflash.lua") { bin = "/test/rexflash", scrollback = 0 }
actions.rexflash_hint.run(context)
local cmd_sb0 = layers[#layers].layout.block.options.command
local _, cap_sb0 = find_flag(cmd_sb0, "--capture-file")
assert(read_and_remove(cap_sb0) == "live-only\r\n")
assert(find_flag(cmd_sb0, "--capture-live") ~= nil)
assert(find_flag(cmd_sb0, "--no-history") ~= nil)

-- 10. View failure reporting.
rex.session.view = function() return nil, "view failed" end
local ok_view, err_view = pcall(actions.rexflash_hint.run, context)
assert(not ok_view and tostring(err_view):find("view failed", 1, true))
print("PASS: hybrid two-stage prefetch, temp file cleanup, fallback, and source context")
