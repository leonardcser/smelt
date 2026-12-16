const DIALOG_LUA: &str = include_str!("../../../runtime/lua/smelt/dialog.lua");
const PS_LUA: &str = include_str!("../../../runtime/lua/smelt/commands/ps.lua");
const BAR_LUA: &str = include_str!("../../../runtime/lua/smelt/_bar.lua");

fn install_source_registry(lua: &mlua::Lua) {
    let registry = lua
        .load(include_str!("../../../runtime/lua/smelt/ui/registry.lua"))
        .eval::<mlua::Table>()
        .unwrap();
    lua.globals()
        .get::<mlua::Table>("package")
        .unwrap()
        .get::<mlua::Table>("loaded")
        .unwrap()
        .set("smelt.ui.registry", registry)
        .unwrap();
    lua.load(include_str!("../../../runtime/lua/smelt/ui/catalog.lua"))
        .exec()
        .unwrap();
}
const DETACH_LUA: &str = include_str!("../../../runtime/lua/smelt/_detach.lua");
const PROMPT_CHROME_LUA: &str = include_str!("../../../runtime/lua/smelt/prompt_chrome.lua");
const COPY_LUA: &str = include_str!("../../../runtime/lua/smelt/commands/copy.lua");
const LABEL_VALUE_LUA: &str = include_str!("../../../runtime/lua/smelt/label_value.lua");
const SESSION_TREE_LUA: &str = include_str!("../../../runtime/lua/smelt/session_tree.lua");
const BANNER_LUA: &str = include_str!("../../../runtime/lua/smelt/banner.lua");
const BANNER_PLUGIN_LUA: &str = include_str!("../../../runtime/lua/smelt/plugins/banner.lua");
const BASH_LUA: &str = include_str!("../../../runtime/lua/smelt/tools/bash.lua");
const WEB_FETCH_LUA: &str = include_str!("../../../runtime/lua/smelt/tools/web_fetch.lua");
const WEB_SEARCH_LUA: &str = include_str!("../../../runtime/lua/smelt/tools/web_search.lua");
const TRANSCRIPT_DEFAULTS_LUA: &str =
    include_str!("../../../runtime/lua/smelt/transcript/defaults.lua");
const SCROLL_PILLS_LUA: &str = include_str!("../../../runtime/lua/smelt/plugins/scroll_pills.lua");
const NOTIFICATIONS_LUA: &str = include_str!("../../../runtime/lua/smelt/notifications.lua");
const NOTIFY_COMMAND_LUA: &str = include_str!("../../../runtime/lua/smelt/commands/notify.lua");
const TURN_NOTIFICATIONS_LUA: &str =
    include_str!("../../../runtime/lua/smelt/plugins/turn_notifications.lua");
const WORKTREE_COMMAND_LUA: &str = include_str!("../../../runtime/lua/smelt/commands/worktree.lua");
const USAGE_LUA: &str = include_str!("../../../runtime/lua/smelt/commands/usage.lua");
const USAGE_CACHE_LUA: &str = include_str!("../../../runtime/lua/smelt/commands/usage/cache.lua");
const USAGE_PROVIDER_LUA: &str = include_str!("../../../runtime/lua/smelt/usage_provider.lua");

fn install_explicit_api_fixtures(lua: &mlua::Lua) {
    lua.load(
        r#"
        function __smelt_style_stub()
          return {
            resolve = function(style) return type(style) == 'table' and style or {} end,
            merge = function(base, patch)
              local out = {}
              for _, style in ipairs({ base, patch }) do
                if type(style) == 'string' then out.hl_group = style
                else for key, value in pairs(style) do out[key] = value end end
              end
              return out
            end,
          }
        end

        function __smelt_notify_stub(notices, errors)
          return {
            info = function(msg) if notices then notices[#notices + 1] = msg end end,
            error = function(msg) if errors then errors[#errors + 1] = msg end end,
            warn = function() end,
          }
        end

        function __smelt_signal_stub(cells, values)
          values = values or {}
          return {
            get = function(name) return values[name] end,
            set = function(name, value) values[name] = value end,
            on = function(name, fn) cells[name] = fn end,
          }
        end
        "#,
    )
    .exec()
    .expect("install explicit API fixtures");
}

fn bootstrap_fixture_environment(lua: &mlua::Lua, path: &'static str) -> mlua::Table {
    assert!(
        smelt_core::lua::runtime::BOOTSTRAP_CHUNKS
            .iter()
            .any(|chunk| chunk.path == path),
        "missing bootstrap manifest entry for {path}"
    );
    smelt_core::lua::module::bootstrap_chunk_environment(lua, true)
        .unwrap_or_else(|error| panic!("build bootstrap fixture environment for {path}: {error}"))
}

fn load_transcript_defaults(lua: &mlua::Lua) {
    let environment = bootstrap_fixture_environment(lua, "transcript/defaults.lua");
    let internal: mlua::Table = lua
        .load(
            r#"
            return {
              layout = {
                __is_node = function(value)
                  return type(value) == "table" and type(value.kind) == "string"
                end,
              },
            }
            "#,
        )
        .eval()
        .expect("trusted transcript fixture capabilities");
    environment
        .raw_set("__smelt_internal", internal)
        .expect("install transcript fixture capabilities");
    lua.load(TRANSCRIPT_DEFAULTS_LUA)
        .set_name("transcript/defaults.lua")
        .set_environment(environment)
        .exec()
        .expect("load transcript defaults");
}

#[test]
fn bash_summary_shows_background_or_timeout() {
    let lua = mlua::Lua::new();
    lua.load(
        r#"
        package.loaded["smelt.transcript.defaults"] = {}
        package.loaded["smelt._detach"] = {}
        __smelt_internal = { tools = { with_watchdog = function(def) return def end } }
        smelt = {
          tools = {
            builtin = function(name) return { name = name } end,
            register = function(def) bash_tool = def end,
          },
          transcript = { register_tool = function() end },
        }
        "#,
    )
    .exec()
    .expect("install bash fixtures");
    lua.load(BASH_LUA).exec().expect("load bash tool");
    lua.load(
        r#"
        local function label(args)
          args.command = "echo ok"
          return bash_tool.summary(args)[1][2].text
        end
        assert(label({}) == "(timeout: 2m 0s)", label({}))
        assert(label({ timeout_ms = 2000 }) == "(timeout: 2s)")
        assert(label({ run_mode = "background" }) == "background")
        assert(label({ run_mode = "background_no_followup" }) == "background")
        "#,
    )
    .exec()
    .expect("check bash summaries");
}

fn load_web_fetch(lua: &mlua::Lua) {
    let environment = smelt_core::lua::module::bootstrap_chunk_environment(lua, true)
        .expect("build web_fetch fixture environment");
    let internal: mlua::Table = environment
        .raw_get("__smelt_internal")
        .expect("trusted web_fetch fixture capabilities");
    let tools = lua.create_table().expect("web_fetch tool capabilities");
    tools
        .set(
            "with_watchdog",
            lua.create_function(|_, tool: mlua::Table| Ok(tool))
                .expect("web_fetch watchdog fixture"),
        )
        .expect("install web_fetch watchdog fixture");
    internal
        .set("tools", tools)
        .expect("install web_fetch tool capabilities");
    let http: mlua::Table = lua
        .load("return { __cache_read = function() return nil end, __cache_write = function() end }")
        .eval()
        .expect("web_fetch cache fixture");
    internal
        .set("http", http)
        .expect("install web_fetch cache fixture");
    lua.load(WEB_FETCH_LUA)
        .set_name("tools/web_fetch.lua")
        .set_environment(environment)
        .exec()
        .expect("load web_fetch");
}

fn install_notifications_preload(lua: &mlua::Lua) {
    lua.globals()
        .set("__NOTIFICATIONS_LUA", NOTIFICATIONS_LUA)
        .expect("install notifications lua source");
    lua.load(
        r#"
        package.preload["smelt.notifications"] = function()
          return assert(load(__NOTIFICATIONS_LUA, "smelt/notifications.lua"))()
        end
        "#,
    )
    .exec()
    .expect("install notification module preload");
}

/// Opens `/usage` with `provider` active and returns the dialog text. `stubs`
/// is a Lua table constructor with the `auth` and `parse` fields it reads.
fn render_usage(provider: &str, stubs: &str) -> (mlua::Lua, String) {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.globals()
        .set("__USAGE_CACHE_LUA", USAGE_CACHE_LUA)
        .expect("install usage cache source");
    lua.globals()
        .set("__USAGE_PROVIDER_LUA", USAGE_PROVIDER_LUA)
        .expect("install usage provider source");
    lua.globals()
        .set("__USAGE_PROVIDER", provider)
        .expect("install usage provider");
    lua.load(format!(
        r#"
        package.preload["smelt.commands.usage.cache"] = function()
          return assert(load(__USAGE_CACHE_LUA, "smelt/commands/usage/cache.lua"))()
        end
        package.preload["smelt.usage_provider"] = function()
          return assert(load(__USAGE_PROVIDER_LUA, "smelt/usage_provider.lua"))()
        end
        package.loaded["smelt.modal"] = {{ open = function() end }}

        local stubs = {stubs}
        smelt = {{
          __last_buf = nil,
          __command = nil,
          events = {{ on = function(name, fn) if name == "ready" then smelt.__ready = fn end end }},
          signal = {{
            get = function(name) if name == "model" then return "usage-model" end end,
            on = function(name, fn) smelt.__model_changed = fn end,
          }},
          cmd = {{ register = function(name, fn) if name == "usage" then smelt.__command = fn end end }},
          log = {{ warn = function() end }},
          notify = __smelt_notify_stub(nil, nil),
          spawn = function(fn) fn() end,
          task = {{ external = function(fn) return fn(1) end, resume = function() end }},
          reg = {{ new = function(cleanup)
            local close = smelt.__close
            smelt.__close = function() cleanup(); close() end
          end }},
          timer = {{ every = function(ms, fn)
            smelt.__tick = fn
            smelt.reg.new(function() if smelt.__tick == fn then smelt.__tick = nil end end)
          end }},
          model = {{
            list = function() return {{ {{ key = "usage-model", provider = __USAGE_PROVIDER, api_base = "" }} }} end,
            pricing = function() return {{ source = "none" }} end,
          }},
          session = {{ status = function() return {{ cost = 0 }} end }},
          text = {{ format_cost = function() return "$0.00" end, width = utf8.len, fit = function(s) return s end }},
          __now = 1700000000,
          time = {{ now_ms = function() return smelt.__now * 1000 end, monotonic_ms = function() return smelt.__now * 1000 end, format = function(fmt, opts) return os.date(fmt, ((opts and opts.at) or smelt.__now * 1000) // 1000) end }},
          auth = stubs.auth,
          parse = stubs.parse,
          json = {{ encode = function() return "{{}}" end }},
          buf = {{
            new = function()
              local buf = {{ rows = {{}} }}
              function buf:set_lines(rows) self.rows = rows end
              smelt.__last_buf = buf
              return buf
            end,
          }},
          ui = {{
            show = function(spec)
              smelt.__close = function() end
              for _, panel in ipairs(spec.panels) do panel[1]() end
            end,
            composer = function() return function(_, opts) return opts.default end end,
            leaf = function(win) return win end,
            frame = function(node) return node end,
            vbox = function(children) return children end,
            text = function(opts) return opts end,
          }},
          dialog = {{
            menu = function(items, opts)
              smelt.__actions = items
              smelt.__submit = function(choice) return opts.on_submit(nil, choice) end
              return {{
                win = function() return {{ on = function() end }} end,
                set_items = function(_, value) smelt.__actions = value end,
              }}
            end,

          }},
        }}
        smelt.auth.usage_scope = function() return "test-account" end
        "#
    ))
    .exec()
    .expect("install usage command stubs");
    install_source_registry(&lua);
    lua.load(include_str!("../../../runtime/lua/smelt/ui/charts.lua"))
        .exec()
        .expect("load charts");
    lua.load(USAGE_LUA).exec().expect("load usage command");

    let rendered: String = lua
        .load(
            r#"
            assert(smelt.__command)()
            local parts = {}
            for _, line in ipairs(assert(smelt.__last_buf).rows) do
              for _, span in ipairs(line) do
                parts[#parts + 1] = span.text or ""
              end
              parts[#parts + 1] = "\n"
            end
            return table.concat(parts)
            "#,
        )
        .eval()
        .expect("render usage dialog");
    (lua, rendered)
}

#[test]
fn usage_command_renders_codex_reset_times() {
    let (lua, rendered) = render_usage(
        "codex",
        r#"{
          auth = {
            managed_usage = function(provider)
              assert(provider == "codex")
              return { limits = {
                { label = "5h limit", used = 25, limit = 100, reset_at_ms = 1700000000000 },
              } }
            end,
          },
        }"#,
    );
    let expected: String = lua
        .load(r#"return "resets " .. os.date("%b %d %H:%M", 1700000000)"#)
        .eval()
        .expect("format expected reset");

    assert!(
        rendered.contains(&expected),
        "rendered usage was:\n{rendered}"
    );
    assert!(!USAGE_LUA.contains("os.date"));
}

#[test]
fn usage_command_shows_the_limits_claude_code_reports() {
    let (_, rendered) = render_usage(
        "claude-code",
        r#"{
          auth = {
            managed_usage = function(provider)
              assert(provider == "claude-code")
              return { limits = {
                { label = "5h limit", used = 42, limit = 100, reset_at_ms = 1700000000000 },
                { label = "Fable 7d limit", used = 3, limit = 100 },
              } }
            end,
          },
        }"#,
    );

    for expected in [
        "Claude Code",
        "5h limit",
        "42% used",
        "resets ",
        "Fable 7d limit",
    ] {
        assert!(
            rendered.contains(expected),
            "{expected} missing from:\n{rendered}"
        );
    }
    assert!(!rendered.contains("No subscription usage"), "{rendered}");
}

#[test]
fn usage_command_keeps_last_report_and_shows_refresh_failure() {
    let (lua, _) = render_usage(
        "claude-code",
        r#"{
          auth = { managed_usage = function()
            return { limits = { { label = "5h limit", used = 42, limit = 100 } } }
          end },
        }"#,
    );
    lua.load(
        r#"
        smelt.auth.managed_usage = function() return nil, "connection failed" end
        smelt.__now = smelt.__now + 61
        smelt.__command()
        local text = ""
        for _, line in ipairs(smelt.__last_buf.rows) do
          for _, span in ipairs(line) do text = text .. (span.text or "") end
        end
        assert(text:find("42%% used"), text)
        assert(text:find("connection failed", 1, true), text)
    "#,
    )
    .exec()
    .expect("retain cached usage on failure");
}

#[test]
fn usage_command_prefetches_selected_claude_code() {
    let (lua, _) = render_usage(
        "claude-code",
        r#"{
      auth = { managed_usage = function() return { limits = {} } end },
    }"#,
    );
    lua.load(
        r#"
        package.loaded["smelt.commands.usage.cache"] = nil
        local calls = 0
        smelt.auth.managed_usage = function(provider)
          assert(provider == "claude-code")
          calls = calls + 1
          return { limits = {} }
        end
        assert(load(...))()
        smelt.__ready()
        assert(calls == 1, "Claude Code was not prefetched")
        smelt.__command()
        assert(calls == 1, "opening usage ignored prefetch")
        smelt.__submit({ item = { action = "refresh" } })
        assert(calls == 2, "manual refresh reused cache")
        __USAGE_PROVIDER = "anthropic"
        smelt.__model_changed()
        assert(calls == 2, "unsupported provider fetched subscription usage")
        __USAGE_PROVIDER = "claude-code"
        smelt.__now = smelt.__now + 61
        smelt.__model_changed()
        assert(calls == 3, "model selection did not prefetch")
    "#,
    )
    .call::<()>(USAGE_LUA)
    .expect("prefetch Claude Code at startup");
}

#[test]
fn usage_cache_deduplicates_retains_failures_and_serializes_mutations() {
    let lua = mlua::Lua::new();
    lua.load(
        r#"
      jobs, updates = {}, {}
      now = 100
      smelt = {
        spawn = function(fn) jobs[#jobs + 1] = fn end,
        time = {
          now_ms = function() return now * 1000 end,
          monotonic_ms = function() return now * 1000 end,
        },
        log = { warn = function() end },
      }
    "#,
    )
    .exec()
    .unwrap();
    let cache: mlua::Table = lua.load(USAGE_CACHE_LUA).eval().unwrap();
    lua.load(
        r#"
      local cache = ...
      local key = cache.key("codex", "account-a")
      assert(key ~= cache.key("codex", "account-b"))
      local calls = 0
      local function fetch() calls = calls + 1; return { limits = { 42 } } end
      local function changed(entry) updates[#updates + 1] = entry end
      cache.subscribe(key, changed)
      cache.prefetch(key, fetch)
      cache.refresh(key, fetch)
      assert(#jobs == 1 and cache.get(key).refreshing)
      table.remove(jobs, 1)()
      assert(calls == 1 and cache.get(key).report.limits[1] == 42)
      cache.prefetch(key, fetch)
      assert(#jobs == 0)
      now = 161
      cache.prefetch(key, function() return nil, "offline" end)
      table.remove(jobs, 1)()
      local failed = cache.get(key)
      assert(failed.report.limits[1] == 42 and failed.error == "offline")
      assert(failed.fetched_at_ms == 100000 and not failed.refreshing)
      cache.refresh(key, function() error("broken") end)
      table.remove(jobs, 1)()
      assert(cache.get(key).report.limits[1] == 42)
      assert(cache.get(key).error:find("broken"))
      cache.refresh(key, function() return { limits = { 99 } } end)
      cache.redeem(key, nil, function() error("redemption raced a read") end, function() end)
      assert(#jobs == 1, "redemption started while usage was refreshing")
      table.remove(jobs, 1)()
      assert(cache.get(key).report.limits[1] == 99 and cache.get(key).error == nil)
      local redemptions = 0
      cache.redeem(key, nil, function() redemptions = redemptions + 1; return "redeemed" end, function() end)
      cache.redeem(key, nil, function() error("duplicate redemption") end, function() end)
      cache.refresh(key, fetch)
      assert(#jobs == 1 and cache.get(key).redeeming, "redemption was not serialized")
      table.remove(jobs, 1)()
      assert(redemptions == 1 and not cache.get(key).redeeming)
      local count = #updates
      cache.unsubscribe(key, changed)
      cache.refresh(key, fetch)
      table.remove(jobs, 1)()
      assert(#updates == count, "closed dialog still subscribed")
    "#,
    )
    .call::<()>(cache)
    .expect("usage cache lifecycle");
}

#[test]
fn usage_command_scopes_cached_reports_to_credentials() {
    let (lua, _) = render_usage(
        "codex",
        r#"{
      auth = { managed_usage = function()
        return { limits = { { label = "old-account", used = 50, limit = 100 } } }
      end },
    }"#,
    );
    lua.load(
        r#"
      smelt.auth.usage_scope = function() return "new-account" end
      smelt.auth.managed_usage = function() return nil, "not logged in" end
      smelt.__command()
      local text = ""
      for _, line in ipairs(smelt.__last_buf.rows) do
        for _, span in ipairs(line) do text = text .. (span.text or "") end
      end
      assert(not text:find("old-account", 1, true), text)
      assert(text:find("not logged in", 1, true), text)
      assert(#smelt.__actions == 1, "a failed report offers no reset")
    "#,
    )
    .exec()
    .expect("isolate account reports");
}

#[test]
fn usage_command_redeems_from_report_and_refreshes_after_mutation() {
    let (lua, _) = render_usage(
        "codex",
        r#"{
      auth = { managed_usage = function()
        return { reset_credits = { count = 1 }, limits = {} }
      end },
    }"#,
    );
    lua.load(
        r#"
      local modal
      package.loaded["smelt.modal"].open = function(opts) modal = opts end
      assert(not smelt.__actions[2].disabled)
      smelt.__submit({ item = smelt.__actions[2] })
      assert(modal)
      local consumed, fetched = 0, 0
      smelt.auth.redeem_usage_reset = function(provider, opts)
        assert(provider == "codex" and opts.scope == "test-account" and opts.request_id:find("smelt-", 1, true))
        assert(smelt.__actions[2].disabled, "redemption remained enabled in flight")
        consumed = consumed + 1
        return "Redeemed reset credit."
      end
      smelt.auth.managed_usage = function()
        fetched = fetched + 1
        return { reset_credits = { count = 0 }, limits = {} }
      end
      modal.on_submit("redeem")
      modal.on_submit("redeem")
      assert(consumed == 1 and fetched == 1, "redemption was repeated or refresh was skipped")
      assert(smelt.__actions[2].disabled)
    "#,
    )
    .exec()
    .expect("redeem credit once and refresh cached report");
}

#[test]
fn usage_command_redeems_the_chosen_claude_code_reset() {
    let (lua, rendered) = render_usage(
        "claude-code",
        r#"{
      auth = { managed_usage = function()
        return { limits = {}, reset_credits = { count = 3, inventory = {}, options = {
          { id = "session", label = "5h usage reset", refills = "5h limit",
            description = "Refills your 5h limit.", count = 2 },
          { id = "fable", label = "Fable reset", refills = "Fable allowance",
            description = "Refills your Fable allowance.\nIt does not reset your whole week.",
            count = 1, expires_at_ms = 1700086400000 },
        } } }
      end },
    }"#,
    );
    assert!(rendered.contains("  resets\n"), "{rendered}");
    assert!(
        rendered.contains("5h usage reset  2 left  does not expire  refills 5h limit"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Fable reset     1 left  expires Nov 15   refills Fable allowance"),
        "{rendered}"
    );
    lua.load(
        r#"
      local modal
      package.loaded["smelt.modal"].open = function(opts) modal = opts end
      local actions = smelt.__actions
      assert(#actions == 3, "each reset kind is one action")
      assert(actions[2].label == "Redeem 5h usage reset" and not actions[2].disabled)
      assert(actions[3].label == "Redeem Fable reset" and not actions[3].disabled)
      local ids = {}
      smelt.auth.redeem_usage_reset = function(provider, opts)
        assert(provider == "claude-code" and opts.scope == "test-account")
        ids[#ids + 1] = { credit = opts.credit_id, request = opts.request_id }
        if #ids == 1 then error("lost connection") end
        return "Redeemed reset credit."
      end
      smelt.__submit({ item = actions[3] })
      local text = {}
      for _, line in ipairs(modal.lines) do
        local row = ""
        for _, span in ipairs(line) do row = row .. span.text end
        text[#text + 1] = row
      end
      assert(text[1] == "Redeem one Claude Code Fable reset?", text[1])
      assert(text[2] == "Refills your Fable allowance." and text[3] == "It does not reset your whole week.",
        "each sentence of the description is its own line")
      modal.on_submit("redeem")
      smelt.__submit({ item = smelt.__actions[2] })
      modal.on_submit("redeem")
      assert(#ids == 2 and ids[1].credit == "fable" and ids[2].credit == "session")
      assert(ids[1].request ~= ids[2].request, "different resets shared one claim")
    "#,
    )
    .exec()
    .expect("redeem the chosen Claude Code reset");
}

#[test]
fn usage_command_shows_over_limit_percentage_without_overflowing_bar() {
    let (_, rendered) = render_usage(
        "claude-code",
        r#"{
      auth = { managed_usage = function()
        return { limits = { { label = "5h limit", used = 125, limit = 100 } } }
      end },
    }"#,
    );
    assert!(rendered.contains("125% used"), "{rendered}");
}

#[test]
fn usage_command_refreshes_visible_reports_and_stops_on_close() {
    let (lua, _) = render_usage(
        "codex",
        r#"{
      auth = { managed_usage = function()
        return { reset_credits = { count = 1 }, limits = {} }
      end },
    }"#,
    );
    lua.load(
        r#"
      local jobs, calls = {}, 0
      smelt.spawn = function(fn) jobs[#jobs + 1] = fn end
      smelt.auth.managed_usage = function()
        calls = calls + 1
        return { reset_credits = { count = 0 }, limits = {} }
      end
      smelt.__now = smelt.__now + 60
      assert(smelt.__tick, "visible usage has no freshness check")()
      assert(smelt.__actions[2].disabled, "stale credits can still be spent")
      assert(#jobs == 1)
      smelt.__tick()
      assert(#jobs == 1, "visible refresh was not deduplicated")
      jobs[1]()
      assert(calls == 1 and smelt.__actions[2].disabled)
      smelt.__close()
      assert(smelt.__tick == nil, "closed usage still polls")
    "#,
    )
    .exec()
    .expect("refresh visible usage");
}

#[test]
fn usage_command_disables_expired_credits_before_cache_ttl() {
    let (lua, _) = render_usage(
        "codex",
        r#"{
      auth = { managed_usage = function()
        return { reset_credits = { count = 1, inventory = { { expires_at_ms = 1700000001000 } } }, limits = {} }
      end },
    }"#,
    );
    lua.load(
        r#"
      local jobs = {}
      smelt.spawn = function(fn) jobs[#jobs + 1] = fn end
      smelt.__now = smelt.__now + 2
      smelt.__tick()
      assert(#jobs == 1 and smelt.__actions[2].disabled)
      jobs[1]()
      assert(smelt.__actions[2].disabled, "expired inventory became redeemable after refresh")
    "#,
    )
    .exec()
    .expect("expire known reset credits immediately");
}

#[test]
fn usage_command_recovers_from_redemption_exceptions_with_same_request_id() {
    let (lua, _) = render_usage(
        "codex",
        r#"{
      auth = { managed_usage = function()
        return { reset_credits = { count = 2 }, limits = {} }
      end },
    }"#,
    );
    lua.load(r#"
      local modal, requests = nil, {}
      package.loaded["smelt.modal"].open = function(opts) modal = opts end
      smelt.auth.redeem_usage_reset = function(provider, opts)
        requests[#requests + 1] = opts.request_id
        if #requests == 1 then error("lost connection") end
        return "This reset request was already redeemed."
      end
      smelt.__submit({ item = smelt.__actions[2] })
      modal.on_submit("redeem")
      assert(not smelt.__actions[1].disabled and not smelt.__actions[2].disabled, "exception left usage locked")
      smelt.__submit({ item = smelt.__actions[2] })
      modal.on_submit("redeem")
      assert(#requests == 2 and requests[1] == requests[2], "retry can spend a second credit")
    "#).exec().expect("recover uncertain redemption without double spending");
}

#[test]
fn usage_command_rebinds_scope_during_deferred_fetch() {
    let (lua, _) = render_usage(
        "codex",
        r#"{
      auth = { managed_usage = function()
        return { limits = { { label = "old-account", used = 50, limit = 100 } } }
      end },
    }"#,
    );
    lua.load(r#"
      local jobs, calls = {}, 0
      smelt.spawn = function(fn) jobs[#jobs + 1] = coroutine.create(fn) end
      smelt.auth.managed_usage = function()
        calls = calls + 1
        local call = calls
        if call == 1 then coroutine.yield() end
        return { limits = { { label = call == 1 and "wrong-account" or "new-account", used = 2, limit = 100 } } }
      end
      smelt.__submit({ item = { action = "refresh" } })
      assert(coroutine.resume(jobs[1]))
      smelt.auth.usage_scope = function() return "new-account" end
      smelt.__tick()
      assert(#jobs == 2)
      assert(coroutine.resume(jobs[2]))
      assert(coroutine.resume(jobs[1]))
      local text = ""
      for _, line in ipairs(smelt.__last_buf.rows) do
        for _, span in ipairs(line) do text = text .. (span.text or "") end
      end
      assert(text:find("new-account", 1, true), text)
      assert(not text:find("wrong-account", 1, true) and not text:find("old-account", 1, true), text)
    "#).exec().expect("discard late cross-account results and rebind visible dialog");
}

#[test]
fn usage_redemption_unwinds_cancellation_after_origin_dialog_closes() {
    let (lua, _) = render_usage(
        "codex",
        r#"{
      auth = { managed_usage = function()
        return { reset_credits = { count = 2 }, limits = {} }
      end },
    }"#,
    );
    lua.load(r#"
      local modal, jobs, ids = nil, {}, {}
      local close_origin = smelt.__close
      package.loaded["smelt.modal"].open = function(opts) modal = opts end
      smelt.spawn = function(fn) jobs[#jobs + 1] = coroutine.create(fn) end
      smelt.auth.redeem_usage_reset = function(provider, opts)
        ids[#ids + 1] = opts.request_id
        if #ids == 1 then
          coroutine.yield()
          error("cancelled")
        end
        return "This reset request was already redeemed."
      end
      smelt.__submit({ item = smelt.__actions[2] })
      modal.on_submit("redeem")
      assert(coroutine.resume(jobs[1]))
      smelt.__command()
      assert(smelt.__actions[1].disabled and #smelt.__actions == 1, "second dialog ignored in-flight redemption")
      close_origin()
      assert(coroutine.resume(jobs[1]))
      assert(not smelt.__actions[1].disabled and #jobs == 1, "closed origin restarted work or left account locked")
      smelt.__submit({ item = { action = "refresh" } })
      assert(coroutine.resume(jobs[2]))
      smelt.__submit({ item = smelt.__actions[2] })
      modal.on_submit("redeem")
      assert(coroutine.resume(jobs[3]))
      assert(#ids == 2 and ids[1] == ids[2], "uncertain outcome lost its id across dialogs")
      assert(coroutine.resume(jobs[4]))
    "#).exec().expect("unwind deferred cancellation and share retry state across dialogs");
}

/// Load `/worktree` against stubs. The picker stub records its items and picks
/// the row at `_G.pick`; notices and cwd switches are recorded too.
fn worktree_command_fixture(list: &str) -> mlua::Lua {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(format!(
        r#"
        notices, errors, switched = {{}}, {{}}, {{}}
        smelt = {{
          keymap = {{ scope = function() end }},
          label_value = {{}},
          notify = __smelt_notify_stub(notices, errors),
          os = {{ cwd = function() return "/repo" end }},
          worktree = {{ list = function() {list} end }},
          session = {{
            switch_cwd = function(path)
              switched[#switched + 1] = path
              return {{ cwd = path }}
            end,
          }},
          picker = {{
            new = function(spec)
              picked_items = spec.items
              return {{ wait = function() return {{ action = "enter", item = spec.items[_G.pick] }} end }}
            end,
          }},
          cmd = {{ register = function(name, fn) if name == "worktree" then worktree_command = fn end end }},
        }}
        "#
    ))
    .exec()
    .expect("install worktree command stubs");
    install_source_registry(&lua);
    lua.load(WORKTREE_COMMAND_LUA)
        .set_name("commands/worktree.lua")
        .exec()
        .expect("load worktree command");
    lua
}

#[test]
fn worktree_picker_marks_current_and_switches_to_existing_paths() {
    let lua = worktree_command_fixture(
        r#"return {
          { name = "worktree-command", branch = "worktree-command", path = "/repo/.worktrees/worktree-command", current = true },
          { name = "feature", branch = "feature", path = "/repo/.worktrees/feature", current = false },
        }"#,
    );

    let (create_action, current_label, current_desc, other_action, other_desc, switched): (
        String,
        String,
        String,
        String,
        String,
        String,
    ) = lua
        .load(
            r#"
            _G.pick = 3
            worktree_command("", {}, {})
            local rows = picked_items
            return rows[1].action, rows[2].label, rows[2].description, rows[3].action, rows[3].description, switched[1]
            "#,
        )
        .eval()
        .expect("open worktree picker");

    assert_eq!(create_action, "create");
    assert_eq!(current_label, "worktree-command*");
    assert_eq!(current_desc, "/repo/.worktrees/worktree-command");
    assert_eq!(other_action, "switch");
    assert_eq!(other_desc, "/repo/.worktrees/feature");
    assert_eq!(switched, "/repo/.worktrees/feature");
}

#[test]
fn worktree_picker_shows_list_error() {
    let lua = worktree_command_fixture(r#"return nil, "git failed""#);

    let (label, description): (String, String) = lua
        .load(
            r#"
            _G.pick = 3
            worktree_command("", {}, {})
            return picked_items[3].label, picked_items[3].description
            "#,
        )
        .eval()
        .expect("open worktree picker with list error");

    assert_eq!(label, "could not list worktrees");
    assert_eq!(description, "git failed");
}

#[test]
fn dialog_menu_disabled_items_are_not_selectable_or_submittable() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local next_buf_id = 0
        local last_leaf = nil
        smelt = {
          __last_leaf = nil,
          ns = function(name) return name end,
          log = { error = function() end },
          notify = __smelt_notify_stub(nil, nil),
          keymap = { scope = function() end },
          list = {
            nav = function(move)
              return { next = function() move(1) end, prev = function() move(-1) end }
            end,
          },
          text = {
            width = function(s) return #(s or "") end,
            wrap_prefixed = function(text, width, opts)
              opts = opts or {}
              return { (opts.prefix or "") .. (text or "") }
            end,
          },
          buf = {
            new = function()
              next_buf_id = next_buf_id + 1
              local buf = { id = next_buf_id, rows = {}, marks = {} }
              function buf:set_lines(rows) self.rows = rows; return self end
              function buf:clear_ns() return self end
              function buf:mark(ns, row, col, opts)
                self.marks[#self.marks + 1] = { ns = ns, row = row, col = col, opts = opts }
                return self
              end
              function buf:set_source(text) self.text = text; return self end
              function buf:set_readonly() return self end
              return buf
            end,
          },
          win = {
            new = function(buf, opts)
              local leaf = { buf = buf, opts = opts or {}, keys = {}, cursor_row = (opts and opts.cursor) or 1 }
              function leaf:key(key, fn) self.keys[key] = fn end
              function leaf:scope(name, actions) self.scope_name, self.actions = name, actions end
              function leaf:cursor() return self.cursor_row end
              function leaf:set_cursor(row)
                self.cursor_row = row
                return self
              end
              function leaf:reveal(row, opts)
                self.revealed_row = row
                self.reveal_opts = opts
                return self
              end
              function leaf:on() end
              function leaf:set_renderer(fn) self.renderer = fn end
              function leaf:content_width() return 80 end
              function leaf:set_row_highlights(specs) self.highlights = specs; return self end
              function leaf:focus() end
              function leaf:close() end
              last_leaf = leaf
              smelt.__last_leaf = leaf
              return leaf
            end,
          },
        }
        "#,
    )
    .exec()
    .expect("install dialog stubs");
    lua.load("smelt.style = __smelt_style_stub(); smelt.ui = { composer = function() end }")
        .exec()
        .unwrap();
    let environment = bootstrap_fixture_environment(&lua, "dialog.lua");
    environment
        .raw_get::<mlua::Table>("__smelt_internal")
        .unwrap()
        .set("dialog", lua.create_table().unwrap())
        .unwrap();
    lua.load(DIALOG_LUA)
        .set_name("dialog.lua")
        .set_environment(environment)
        .exec()
        .expect("load dialog module");

    let submitted: Vec<i64> = lua
        .load(
            r#"
            local submitted = {}
            local menu = smelt.dialog.menu({
              { label = "Refresh" },
              { label = "Redeem reset", disabled = true },
              { label = "Cancel" },
            }, {
              on_submit = function(_, choice) submitted[#submitted + 1] = choice.index end,
            })
            local leaf = menu:win()

            menu:set_cursor(2)
            local cursor_skips_disabled = menu:cursor()

            leaf:set_cursor(2)
            leaf.actions.submit()
            local after_disabled_enter = #submitted

            leaf.keys["2"]()
            local after_disabled_digit = #submitted

            leaf.actions.next()
            leaf.actions.submit()
            return { cursor_skips_disabled, after_disabled_enter, after_disabled_digit, submitted[1] or 0 }
            "#,
        )
        .eval()
        .expect("exercise disabled menu items");

    assert_eq!(submitted, [3, 0, 0, 3]);
}

#[test]
fn copy_command_copies_recent_conversation_messages() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local notices = {}
        local errors = {}
        smelt = {
          __commands = {},
          __copied = nil,
          __notices = notices,
          __errors = errors,
          cmd = {
            register = function(name, fn, opts)
              smelt.__commands[name] = { fn = fn, opts = opts }
            end,
          },
          notify = __smelt_notify_stub(notices, errors),
          clipboard = {
            write = function(text) smelt.__copied = text end,
          },
          session = {
            conversation = function()
              return {
                { role = "user", content = "first user" },
                { role = "assistant", content = "first assistant" },
                { role = "user", content = "second user" },
                { role = "assistant", content = "second assistant\n\n" },
              }
            end,
          },
        }
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    lua.load(COPY_LUA).exec().expect("load copy command");

    let (one, two, assistant, yank): (String, String, String, String) = lua
        .load(
            r#"
            smelt.__commands.copy.fn("", {}, {})
            local one = smelt.__copied
            smelt.__commands.copy.fn("2", { "2" }, {})
            local two = smelt.__copied
            smelt.__commands.copy.fn("--role assistant", {}, { role = "assistant" })
            local assistant = smelt.__copied
            smelt.__commands.yank.fn("--headers 1", { "1" }, { headers = true })
            local yank = smelt.__copied
            return one, two, assistant, yank
            "#,
        )
        .eval()
        .expect("run copy commands");

    assert_eq!(one, "second assistant\n\n");
    assert_eq!(
        two,
        "User:\nsecond user\n\nAssistant:\nsecond assistant\n\n"
    );
    assert_eq!(assistant, "second assistant\n\n");
    assert_eq!(yank, "Assistant:\nsecond assistant\n\n");
}

#[test]
fn copy_command_reports_invalid_arguments() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local errors = {}
        smelt = {
          __commands = {},
          __errors = errors,
          cmd = { register = function(name, fn) smelt.__commands[name] = fn end },
          notify = __smelt_notify_stub(nil, errors),
          clipboard = { write = function() end },
          session = { conversation = function() return {} end },
        }
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    lua.load(COPY_LUA).exec().expect("load copy command");

    let err: String = lua
        .load(
            r#"
            smelt.__commands.copy("--role tool", {}, { role = "tool" })
            return smelt.__errors[1]
            "#,
        )
        .eval()
        .expect("run invalid copy command");

    assert_eq!(err, "usage: /copy [--role user|assistant] [--headers] [N]");
}

#[test]
fn session_tree_orders_nested_forks_and_prefixes() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    let tree: mlua::Function = lua
        .load(SESSION_TREE_LUA)
        .set_name("session_tree.lua")
        .eval()
        .expect("load session tree");
    lua.globals().set("session_tree", tree).unwrap();

    let rows: mlua::Table = lua
        .load(
            r#"
            local entries = {
              { id = "old", updated_at_ms = 1, created_at_ms = 1 },
              { id = "root", updated_at_ms = 2, created_at_ms = 2 },
              { id = "fork_a", parent_id = "root", updated_at_ms = 3, created_at_ms = 3 },
              { id = "fork_b", parent_id = "root", updated_at_ms = 4, created_at_ms = 4 },
              { id = "nested", parent_id = "fork_b", updated_at_ms = 5, created_at_ms = 5 },
            }
            local out = session_tree(entries, { order = "asc" })
            local rows = {}
            for i, e in ipairs(out) do
              rows[i] = (e.tree_prefix or "") .. e.id .. ":" .. tostring(e.tree_sort_value)
            end
            return rows
            "#,
        )
        .eval()
        .expect("evaluate tree");
    let got: Vec<String> = rows
        .sequence_values::<String>()
        .collect::<Result<_, _>>()
        .expect("rows");

    assert_eq!(
        got,
        [
            "old:1",
            "root:5",
            "├─ fork_a:3",
            "└─ fork_b:5",
            "   └─ nested:5",
        ]
    );
}

#[test]
fn web_search_auto_prefers_brave_with_stable_transport_options() {
    let lua = mlua::Lua::new();
    lua.load(
        r#"
        smelt = {
          settings = { web_search_provider = "auto", brave_search_api_key_env = "BRAVE_SEARCH_API_KEY" },
          tools = { register = function(tool) smelt.__tool = tool end },
          os = { getenv = function() return "secret" end },
          http = {
            get = function(url, opts)
              smelt.__url = url
              smelt.__opts = opts
              return { status = 200, body = [[{"web":{"results":[{"title":"Result","url":"https://example.com","description":"Found"}]}}]] }
            end,
          },
          json = {
            decode = function()
              return { web = { results = { { title = "Result", url = "https://example.com", description = "Found" } } } }
            end,
          },
        }
        __smelt_internal = {
          http = { __cache_read = function() return nil end, __cache_write = function() end },
          html = { __parse_ddg_results = function() return {} end },
        }
        "#,
    )
    .exec()
    .expect("install web search fixtures");
    lua.load(WEB_SEARCH_LUA).exec().expect("load web_search");

    let (output, uses_brave, encoding, retries): (String, bool, String, i64) = lua
        .load(
            r#"
            local output = smelt.__tool.execute({ query = "reliable fetch" })
            return output,
              smelt.__url:find("api.search.brave.com", 1, true) ~= nil,
              smelt.__opts.headers["Accept-Encoding"],
              smelt.__opts.max_retries
            "#,
        )
        .eval()
        .expect("search with Brave");

    assert!(output.contains("https://example.com"));
    assert!(uses_brave);
    assert_eq!(encoding, "identity");
    assert_eq!(retries, 2);
}

#[test]
fn web_search_duckduckgo_tells_blocks_and_broken_pages_from_empty_results() {
    let lua = mlua::Lua::new();
    lua.load(
        r#"
        smelt = {
          settings = { web_search_provider = "duckduckgo" },
          tools = { register = function(tool) smelt.__tool = tool end },
          http = { get = function() return smelt.__response end },
        }
        __smelt_internal = {
          http = { __cache_read = function() return nil end, __cache_write = function() end },
          html = { __parse_ddg_results = function() return {} end },
        }
        "#,
    )
    .exec()
    .expect("install web search fixtures");
    lua.load(WEB_SEARCH_LUA).exec().expect("load web_search");

    let search = |status: u16, body: &str| -> (String, bool) {
        lua.load(
            r#"
            local status, body = ...
            smelt.__response = { status = status, body = body }
            local output = smelt.__tool.execute({ query = "q" })
            if type(output) == "string" then return output, false end
            return output.content, output.is_error == true
            "#,
        )
        .call((status, body))
        .expect("search output")
    };

    let (blocked, blocked_err) = search(202, r#"<div class="anomaly-modal__box"></div>"#);
    assert!(blocked_err);
    assert!(blocked.contains("blocking searches from this IP address"));

    let (broken, broken_err) = search(200, "<html><body>Something else</body></html>");
    assert!(broken_err);
    assert!(broken.contains("page without results"));

    let (empty, empty_err) = search(200, r#"<div class="no-results__message">No results.</div>"#);
    assert!(!empty_err);
    assert_eq!(empty, "no results found");
}

#[test]
fn web_fetch_renderer_uses_shared_llm_markdown() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local presentations = {}
        smelt = {
          transcript = {
            defaults = {},
            register_tool = function(name, presentation) presentations[name] = presentation end,
            get_tool_presentation = function(name) return presentations[name] end,
          },
          layout = {
            markdown = function(content, opts)
              return { kind = "markdown", content = content, opts = opts or {} }
            end,
            content = function(content_id, opts)
              return { kind = "content", content_id = content_id, opts = opts or {} }
            end,
            text = function(content, opts)
              return { kind = "text", content = content, opts = opts or {} }
            end,
            cap = function(child, opts)
              return { kind = "cap", child = child, opts = opts or {} }
            end,
            vbox = function(items)
              return { kind = "vbox", items = items }
            end,
            gutter = function(child, opts)
              return { kind = "gutter", child = child, opts = opts or {} }
            end,
            runs = function(lines, opts)
              return { kind = "runs", lines = lines, opts = opts or {} }
            end,
            hbox = function(items) return { kind = "hbox", items = items } end,
            line = function(spans) return { kind = "line", spans = spans } end,
            panel = function(child, opts) return { kind = "panel", child = child, opts = opts or {} } end,
            refresh = function(child, opts) return { kind = "refresh", child = child, opts = opts or {} } end,
            separator = function(opts) return { kind = "separator", opts = opts or {} } end,
            code = function(content, opts) return { kind = "code", content = content, opts = opts or {} } end,
          },
          tools = {
            register = function(tool) smelt.__registered_tool = tool end,
          },
        }
        package.loaded["smelt.transcript.defaults"] = smelt.transcript.defaults
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    load_transcript_defaults(&lua);
    load_web_fetch(&lua);

    let (body_kind, output_kind, child_kind, format, dim, rows): (
        String,
        String,
        String,
        String,
        bool,
        i64,
    ) = lua
        .load(
            r###"
            local renderer = assert(smelt.transcript.get_tool_presentation("web_fetch").body)
            local node = renderer({
              args = { prompt = "Summarise" },
              output = { content_id = 42, content_lines = 5, is_error = false },
            }, { limits = { tool_output_rows = 7 } })
            local output = node.items[2]
            return node.kind, output.kind, output.child.kind, output.child.opts.format,
              output.child.opts.dim, output.opts.rows
            "###,
        )
        .eval()
        .expect("render web_fetch body");

    assert_eq!(body_kind, "vbox");
    assert_eq!(output_kind, "cap");
    assert_eq!(child_kind, "content");
    assert_eq!(format, "markdown");
    assert!(dim);
    assert_eq!(rows, 7);
}

#[test]
fn web_fetch_auto_renders_spa_shell_with_installed_browser() {
    let lua = mlua::Lua::new();
    lua.load(
        r#"
        local waited = nil
        smelt = {
          settings = {
            web_fetch_render = "auto",
            web_fetch_renderer_command = "chromium",
          },
          transcript = { register_tool = function() end },
          layout = { text = function() return {} end, vbox = function() return {} end },
          tools = {
            register = function(tool) smelt.__tool = tool end,
          },
          http = {
            get = function(url, opts)
              smelt.__http_opts = opts
              return {
                status = 200,
                final_url = url,
                headers = { ["content-type"] = "text/plain" },
                body = '<html><body><div id="root"></div><script src="app.js"></script></body></html>',
              }
            end,
          },
          html = {
            convert = function(source)
              local content = source:find("Rendered article", 1, true) and "Rendered article content" or ""
              return { title = "Page", links = {}, content = content }
            end,
          },
          process = {
            run = function(command, args, opts)
              smelt.__browser = { command = command, args = args, opts = opts }
              return {
                exit_code = 0,
                stdout = "renderer-json",
                stderr = "",
              }
            end,
          },
          __renderer_final_url = "https://example.com/final",
          json = {
            encode = function(value)
              smelt.__renderer_request = value
              return "request-json"
            end,
            decode = function()
              return {
                status = 200,
                final_url = smelt.__renderer_final_url,
                html = "<html><head><title>Page</title></head><body>Rendered article</body></html>",
                truncated = false,
              }
            end,
          },
          time = { monotonic_ms = function() return 1000 end },
          task = {
            resume = function(_, value) waited = value end,
            external = function(start) start(1); return waited end,
          },
          engine = {
            ask = function(opts)
              smelt.__question = opts.question
              opts.on_response({ content = "rendered answer" }, nil)
            end,
          },
          model = { preferred = function() return nil end },
        }
        package.loaded["smelt.transcript.defaults"] = {
          render_llm_markdown_tail = function() return {} end,
        }
        "#,
    )
    .exec()
    .expect("install web fetch fixtures");
    load_web_fetch(&lua);

    let (
        output,
        command,
        max_bytes,
        retries,
        rendered,
        renderer_url,
        stdin,
        renderer_output_bytes,
        rejected,
    ): (String, String, i64, i64, bool, String, String, i64, bool) = lua
        .load(
            r#"
            local output = smelt.__tool.execute({
              url = "https://example.com/app",
              prompt = "What is on the page?",
            })
            smelt.__renderer_final_url = "https://attacker.example/final"
            local rejected = smelt.__tool.execute({
              url = "https://example.com/app",
              prompt = "What is on the page?",
            })
            return output, smelt.__browser.command, smelt.__http_opts.max_response_bytes,
              smelt.__http_opts.max_retries,
              smelt.__question:find("Rendered article content", 1, true) ~= nil,
              smelt.__renderer_request.url, smelt.__browser.opts.stdin,
              smelt.__browser.opts.max_output_bytes,
              rejected.is_error == true and rejected.content:find("redirect crossed domains", 1, true) ~= nil
            "#,
        )
        .eval()
        .expect("fetch rendered SPA");

    assert_eq!(output, "rendered answer");
    assert_eq!(command, "chromium");
    assert_eq!(max_bytes, 5 * 1024 * 1024);
    assert_eq!(retries, 2);
    assert!(rendered);
    assert_eq!(renderer_url, "https://example.com/app");
    assert_eq!(stdin, "request-json");
    assert_eq!(renderer_output_bytes, 32 * 1024 * 1024);
    assert!(rejected);
}

#[test]
fn structured_tool_output_uses_shared_code_content() {
    let lua = mlua::Lua::new();
    lua.load(
        r#"
        smelt = {
          transcript = { defaults = {} },
          text = { fit = function(text) return text end },
          layout = {
            text = function(content, opts)
              return { kind = "text", content = content, opts = opts or {} }
            end,
            content = function(content_id, opts)
              return { kind = "content", content_id = content_id, opts = opts or {} }
            end,
            cap = function(child, opts)
              return { kind = "cap", child = child, opts = opts or {} }
            end,
            runs = function(lines, opts)
              return { kind = "runs", lines = lines, opts = opts or {} }
            end,
            code = function(content, opts)
              return { kind = "code", content = content, opts = opts or {} }
            end,
          },
        }
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    load_transcript_defaults(&lua);

    let (node_kind, child_kind, format, lang): (String, String, String, String) = lua
        .load(
            r#"
            local defaults = require("smelt.transcript.defaults")
            local node = defaults.render_tool_output_tail({
              content_id = 42,
              content_lines = 3,
              metadata = { syntax = "json" },
            }, { limits = { tool_output_rows = 20 } })
            return node.kind, node.child.kind, node.child.opts.format, node.child.opts.lang
            "#,
        )
        .eval()
        .expect("render structured tool output");

    assert_eq!(node_kind, "cap");
    assert_eq!(child_kind, "content");
    assert_eq!(format, "code");
    assert_eq!(lang, "json");
}

#[test]
fn ps_details_dialog_uses_list_dialog_height() {
    assert!(PS_LUA.contains("local DIALOG_HEIGHT = \"60%\""));
    assert_eq!(PS_LUA.matches("height = DIALOG_HEIGHT").count(), 2);
    assert!(!PS_LUA.contains("max_height = \"70%\""));
}

fn prompt_chrome_lua_fixture() -> mlua::Lua {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local next_buf_id = 0
        smelt = {
          __wins = {},
          ns = function(name) return name end,
          settings = { show_tokens = true, show_cost = true },
          time = {
            now_ms = function() return 0 end,
            monotonic_ms = function() return 0 end,
            format = function(fmt, opts) return os.date(fmt, ((opts and opts.at) or 0) // 1000) end,
          },
          theme = { current = function() return { light = false } end },
          paint = {
            frame = function() return { invalidate_after = function() end } end,
          },
          timer = {
            every = function() return { remove = function() end } end,
            after = function() return { remove = function() end } end,
          },
          keymap = {
            list = function() return smelt.__keymaps or {} end,
            mode = function() return "i" end,
            key_for = function() return nil end,
            label = function(key) return key end,
          },
          signal = {
            get = function(name)
                if name == "work_state" then return "working" end
                if name == "work_label" then return "run" end
                if name == "work_elapsed_ms" then return 0 end
                if name == "work_retry_attempt" then return 0 end
                if name == "work_retry_remaining_ms" then return 0 end
                if name == "notification_visible" then return false end
                if name == "model" then return "model" end
                if name == "reasoning" then return "off" end
                return smelt.__signals and smelt.__signals[name]
            end,
            on = function(name, fn)
              smelt.__subscribers[name] = fn
              return { remove = function() end }
            end,
          },
          __subscribers = {},
          text = {
            width = function(text)
              local n = 0
              for _ in utf8.codes(text or "") do n = n + 1 end
              return n
            end,
            fit = function(text, width, opts)
              text = text or ""
              width = math.max(width or 0, 0)
              local chars = {}
              for _, code in utf8.codes(text) do chars[#chars + 1] = utf8.char(code) end
              if #chars <= width then return text end
              local suffix = (opts and opts.suffix) or "…"
              if width <= 0 then return "" end
              local out = {}
              for i = 1, math.max(width - utf8.len(suffix), 0) do out[#out + 1] = chars[i] end
              out[#out + 1] = suffix
              return table.concat(out)
            end,
            format_tokens = function(value) return tostring(value) end,
            format_cost = function(value) return string.format("$%.2f", value) end,
            format_duration = function(ms) return tostring(ms // 1000) .. "s" end,
          },
          notify = { error = function(msg) table.insert(_G.__notified_errors, msg) end },
          reg = { new = function(fn) return { remove = fn } end },
          events = { on = function() end },
          terminal = { size = function() return { width = 60, height = 24 } end },
          ui = {
            invalidate = function() end,
            sizer = function() return { set_size = function() end } end,
            leaf = function(win) return { leaf = win } end,
            vbox = function(children) return { vbox = children } end,
          },
          prompt = {
            set_resize_handle = function() end,
            win = { on = function() end },
            queued = function() return {} end,
            has_stash = function() return false end,
            is_empty = function() return smelt.prompt.text() == "" end,
            text = function() return "" end,
            is_modal = function() return false end,
          },
          session = {
            status = function() return { context = { tokens = 1200, window = 10000 }, cost = 0.23 } end,
          },
          model = {
            fast = function() return smelt.__fast or { supported = false, active = false } end,
          },
          reasoning = {},
          buf = {
            new = function()
              next_buf_id = next_buf_id + 1
              local b = { id = next_buf_id, _lines = {}, _marks = {} }
              function b:set_lines(lines) self._lines = lines end
              function b:clear_ns() self._marks = {} end
              function b:mark(ns, row, start_col, opts)
                local style = opts.style or {}
                if type(style) == "string" then style = { hl_group = style } end
                self._marks[#self._marks + 1] = {
                  ns = ns,
                  row = row,
                  start_col = start_col,
                  end_col = opts.end_col,
                  fg = style.fg,
                  hl_group = style.hl_group,
                  bold = style.bold,
                }
              end
              return b
            end,
          },
          win = {
            new = function(buf, opts)
              local w = { _buf = buf, _opts = opts or {} }
              function w:buf() return self._buf end
              function w:content_width() return 60 end
              function w:rect() return { height = 1 } end
              function w:set_renderer(fn) self.renderer = fn end
              function w:invalidate() end
              function w:on() return { remove = function() end } end
              smelt.__wins[w._opts.name] = w
              return w
            end,
          },
        }
        package.loaded["smelt.tips"] = {
          _prompt_tip = function() return nil end,
        }
        "#,
    )
    .exec()
    .expect("install fake smelt api");

    install_source_registry(&lua);
    let bar_src = BAR_LUA.to_string();
    let bar_loader = lua
        .create_function(move |lua, ()| {
            lua.load(
                r#"
                smelt.style = __smelt_style_stub()
                __smelt_internal = {
                  signal = { on_shared = smelt.signal.on },
                  reg = { render = function(fn, ...) return fn(...) end },
                }
                "#,
            )
            .exec()?;
            lua.load(&bar_src).eval::<mlua::Value>()
        })
        .expect("bar loader");
    let package: mlua::Table = lua.globals().get("package").expect("package table");
    let preload: mlua::Table = package.get("preload").expect("preload table");
    preload
        .set("smelt._bar", bar_loader)
        .expect("install bar preload");
    let detach_loader = lua
        .create_function(|lua, ()| lua.load(DETACH_LUA).eval::<mlua::Value>())
        .expect("detach loader");
    preload
        .set("smelt._detach", detach_loader)
        .expect("install detach preload");

    for (name, source) in [
        (
            "smelt.fx",
            include_str!("../../../runtime/lua/smelt/fx.lua"),
        ),
        (
            "smelt.reasoning_source",
            include_str!("../../../runtime/lua/smelt/reasoning_source.lua"),
        ),
    ] {
        let loader = lua
            .create_function(move |lua, ()| lua.load(source).eval::<mlua::Value>())
            .expect("prompt dependency loader");
        preload
            .set(name, loader)
            .expect("install prompt dependency");
    }

    lua.load(PROMPT_CHROME_LUA)
        .exec()
        .expect("load prompt chrome");
    lua
}

#[test]
fn prompt_queue_previews_are_single_line_before_truncation() {
    let lua = prompt_chrome_lua_fixture();
    lua.load(
        r#"
        local queue = assert(smelt.__wins["smelt.prompt.queue"])
        queue.rect = function() return { height = 1 } end
        for _, case in ipairs({
          { "first\nsecond\nthird", "first second third" },
          { "first\r\n\tsecond\n\n  third", "first second third" },
          { "first\rsecond\tthird", "first second third" },
          { "  café\n日本語  ", "café 日本語" },
          { "\n\r\t ", "" },
        }) do
          for _, kind in ipairs({ "turn", "request" }) do
            local row = { text = case[1], kind = kind }
            smelt.prompt.queued = function() return { row } end
            smelt.prompt.queue:invalidate()
            for width = 1, 60 do
              queue.content_width = function() return width end
              queue:renderer()
              local lines = queue:buf()._lines
              assert(#lines == 1)
              local full = (kind == "request" and "» " or "› ") .. case[2]
              local expected = full
              if smelt.text.width(full) > width then
                expected = smelt.text.fit(full, width, { pad = false })
              end
              expected = expected .. string.rep(" ", width - smelt.text.width(expected))
              assert(lines[1] == expected, lines[1] .. " vs " .. expected)
              assert(not lines[1]:find("[\r\n\t]"))
              for _, mark in ipairs(queue:buf()._marks) do
                assert(mark.start_col >= 0 and mark.end_col <= #lines[mark.row])
              end
              assert(row.text == case[1])
            end
          end
        end
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn prompt_queue_keeps_the_stash_marker_when_rows_run_short() {
    let lua = prompt_chrome_lua_fixture();
    lua.load(
        r#"
        smelt.prompt.has_stash = function() return true end
        smelt.prompt.queued = function() return {{ text = "first" }, { text = "second" }} end
        smelt.prompt.queue:invalidate()
        local queue = assert(smelt.__wins["smelt.prompt.queue"])
        local expected = {
          { "Stashed" },
          { "+2 more", "Stashed" },
          { "first", "second", "Stashed" },
        }
        for height = 1, 3 do
          queue.rect = function() return { height = height } end
          queue:renderer()
          local lines = queue:buf()._lines
          assert(#lines == height, #lines)
          for i, want in ipairs(expected[height]) do
            assert(lines[i]:find(want, 1, true), height .. ": " .. table.concat(lines, "|"))
          end
        end
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn prompt_tip_hides_while_stashed_even_when_the_queue_drops_the_marker() {
    let lua = prompt_chrome_lua_fixture();
    lua.load(
        r#"
        local tips = package.loaded["smelt.tips"]
        tips._prompt_tip = function() return { key = "ctrl+s", text = "stash the prompt" } end
        local get = smelt.signal.get
        smelt.signal.get = function(name)
          if name == "work_state" then return "idle" end
          return get(name)
        end
        smelt.prompt.queue:remove("stash")
        local aux = assert(smelt.__wins["smelt.prompt.aux"])
        aux.rect = function() return { height = 1 } end
        aux.content_width = function() return 60 end

        local function shown()
          smelt.prompt.queue:invalidate()
          smelt.prompt.aux:invalidate()
          aux:renderer()
          return aux:buf()._lines[1]
        end
        assert(shown():find("stash the prompt", 1, true), shown())
        smelt.prompt.has_stash = function() return true end
        assert(not shown():find("tip", 1, true), shown())
        "#,
    )
    .exec()
    .unwrap();
}

#[test]
fn prompt_top_renders_fast_mode_marker_before_model() {
    let lua = prompt_chrome_lua_fixture();

    let (text, color, bold, line): (String, Option<String>, Option<bool>, String) = lua
        .load(
            r#"
            smelt.session.status = function() return { model = "model" } end
            smelt.__fast = { supported = true, active = true }
            local top = assert(smelt.__wins["smelt.prompt.top"])
            top:renderer()
            local buf = top:buf()
            local line = buf._lines[1] or ""
            for _, mark in ipairs(buf._marks) do
              local marked = string.sub(buf._lines[mark.row] or "", mark.start_col + 1, mark.end_col)
              if marked == ">>" then return marked, mark.fg, mark.bold, line end
            end
            return "", nil, nil, line
            "#,
        )
        .eval()
        .expect("render fast mode prompt bar");

    assert_eq!(text, ">>");
    assert_eq!(color.as_deref(), Some("Comment"));
    assert_eq!(bold, Some(true));
    assert!(line.contains(">> model"), "{line}");
    assert!(!line.contains(">>model"), "{line}");
}

#[test]
fn prompt_top_source_replaces_a_builtin_in_place() {
    let lua = prompt_chrome_lua_fixture();
    let (before, after): (String, String) = lua
        .load(
            r#"
            local top = assert(smelt.__wins["smelt.prompt.top"])
            top:renderer()
            local before = top:buf()._lines[1]

            smelt.prompt.top:add("model", function()
              return { text = "custom", align_right = true, separated = true, priority = 3 }
            end)
            top:renderer()
            return before, top:buf()._lines[1]
            "#,
        )
        .eval()
        .expect("replace the model source");

    assert!(before.contains("model · 1200 (12%) · $0.23"), "{before}");
    // The replacement keeps the model's slot ahead of tokens and cost.
    assert!(after.contains("custom · 1200 (12%) · $0.23"), "{after}");
    assert!(!after.contains("model"), "{after}");
}

#[test]
fn prompt_top_source_removal_drops_only_that_source() {
    let lua = prompt_chrome_lua_fixture();
    let line: String = lua
        .load(
            r#"
            local top = assert(smelt.__wins["smelt.prompt.top"])
            smelt.prompt.top:remove("cost")
            smelt.prompt.top:remove("indicator")
            top:renderer()
            return top:buf()._lines[1]
            "#,
        )
        .eval()
        .expect("remove sources");

    assert!(line.contains("model · 1200 (12%)"), "{line}");
    assert!(!line.contains("$0.23"), "{line}");
    assert!(!line.contains("run"), "{line}");
}

#[test]
fn prompt_bottom_renders_plugin_sources_into_the_rule() {
    let lua = prompt_chrome_lua_fixture();
    let (plain, line): (String, String) = lua
        .load(
            r#"
            local bottom = assert(smelt.__wins["smelt.prompt.bottom"])
            bottom:renderer()
            local plain = bottom:buf()._lines[1]

            local reg = smelt.prompt.bottom:add("hint", function()
              return {
                { text = "left note", priority = 1 },
                { text = "right note", align_right = true, priority = 2 },
              }
            end)
            bottom:renderer()
            local line = bottom:buf()._lines[1]
            reg:remove()
            bottom:renderer()
            local restored = bottom:buf()._lines[1]
            assert(restored == plain, restored)
            return plain, line
            "#,
        )
        .eval()
        .expect("bottom bar source");

    assert_eq!(plain, "─".repeat(60));
    assert_eq!(line, format!("─ left note {} right note ─", "─".repeat(35)));
}

#[test]
fn prompt_top_builtin_sources_are_reachable_by_name() {
    let lua = prompt_chrome_lua_fixture();
    let (indicator, missing, wrapped): (bool, bool, String) = lua
        .load(
            r#"
            local indicator = smelt.prompt.top:builtin("indicator")
            smelt.prompt.top:add("indicator", {
              signals = indicator.signals,
              render = function(ctx)
                local items = indicator.render(ctx)
                table.insert(items, { text = "wrapped", priority = 1 })
                return items
              end,
            })
            local top = assert(smelt.__wins["smelt.prompt.top"])
            top:renderer()
            return type(indicator.render) == "function",
              smelt.prompt.top:builtin("nope") == nil,
              top:buf()._lines[1]
            "#,
        )
        .eval()
        .expect("wrap the indicator");

    assert!(indicator);
    assert!(missing);
    assert!(wrapped.contains("● … wrapped"), "{wrapped}");
}

#[test]
fn prompt_top_skips_failing_sources_and_accepts_a_single_item() {
    let lua = prompt_chrome_lua_fixture();
    let line: String = lua
        .load(
            r#"
            smelt.prompt.top:add("broken", function() error("boom") end)
            smelt.prompt.top:add("single", function()
              return { text = "solo", align_right = true, priority = 3 }
            end)
            local top = assert(smelt.__wins["smelt.prompt.top"])
            _G.__notified_errors = {}
            top:renderer()
            smelt.prompt.top:invalidate()
            top:renderer()
            assert(#_G.__notified_errors == 2, "the source is notified on each failing repaint")
            assert(_G.__notified_errors[1]:find("source `broken`: .*boom"), _G.__notified_errors[1])
            return top:buf()._lines[1]
            "#,
        )
        .eval()
        .expect("render with a failing source");

    assert!(line.contains("solo"), "{line}");
    assert!(line.contains("model"), "{line}");
}

#[test]
fn prompt_resize_highlight_overrides_top_bar_chrome_and_separator_dots() {
    let lua = prompt_chrome_lua_fixture();

    let (inactive_dots, inactive_bar_dots, active_dots, active_resize_dots, active_dashes, bottom_resize_dashes, bottom_bar_dashes): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = lua
        .load(
            r#"
            local top = assert(smelt.__wins["smelt.prompt.top"])
            local bottom = assert(smelt.__wins["smelt.prompt.bottom"])

            local function marked_text(buf, mark)
              return string.sub(buf._lines[mark.row] or "", mark.start_col + 1, mark.end_col)
            end
            local function count_marks(buf, predicate)
              local n = 0
              for _, mark in ipairs(buf._marks) do
                if predicate(mark, marked_text(buf, mark)) then n = n + 1 end
              end
              return n
            end

            top:renderer()
            local inactive_dots = count_marks(top:buf(), function(_, text) return text == " · " end)
            local inactive_bar_dots = count_marks(top:buf(), function(mark, text)
              return text == " · " and mark.fg == "SmeltSeparator" and mark.hl_group == nil
            end)

            smelt.__subscribers.prompt_resize_active(true)
            top:renderer()
            bottom:renderer()
            local active_dots = count_marks(top:buf(), function(_, text) return text == " · " end)
            local active_resize_dots = count_marks(top:buf(), function(mark, text)
              return text == " · " and mark.hl_group == "SmeltResizeHandle" and mark.fg == nil
            end)
            local active_dashes = count_marks(top:buf(), function(mark, text)
              return text:find("─", 1, true) ~= nil and mark.hl_group == "SmeltResizeHandle" and mark.fg == nil
            end)
            local bottom_resize_dashes = count_marks(bottom:buf(), function(mark, text)
              return text:find("─", 1, true) ~= nil and mark.hl_group == "SmeltResizeHandle" and mark.fg == nil
            end)
            local bottom_bar_dashes = count_marks(bottom:buf(), function(mark, text)
              return text:find("─", 1, true) ~= nil and mark.fg == "SmeltSeparator" and mark.hl_group == nil
            end)
            return inactive_dots, inactive_bar_dots, active_dots, active_resize_dots, active_dashes, bottom_resize_dashes, bottom_bar_dashes
            "#,
        )
        .eval()
        .expect("render prompt bars");

    assert_eq!(inactive_dots, 2);
    assert_eq!(inactive_bar_dots, inactive_dots);
    assert_eq!(active_dots, 2);
    assert_eq!(active_resize_dots, active_dots);
    assert!(active_dashes >= 2);
    assert_eq!(bottom_resize_dashes, 0);
    assert_eq!(bottom_bar_dashes, 1);
}

#[test]
fn ps_details_meta_values_are_label_value_rows() {
    assert!(
        PS_LUA.contains("local label_value = smelt.label_value or require(\"smelt.label_value\")")
    );
    assert!(PS_LUA.contains("append_label_value(lines, \"command\""));
    assert!(LABEL_VALUE_LUA.contains("local separator = opts.separator or \"  \""));
    assert!(!PS_LUA.contains("key .. \":\""));
    assert!(!PS_LUA.contains("META_KEY_WIDTH"));
    assert!(!PS_LUA.contains("styled_lines ="));
}

/// Load the banner plugin with hooks that run as soon as they register: as
/// after a launch when `launch`, otherwise as after a reload.
fn load_banner_plugin(lua: &mlua::Lua, launch: bool) {
    install_explicit_api_fixtures(lua);
    lua.load(
        r#"
        paint_handlers = {}
        timers = {}
        banner_width = 80
        smelt = {
          text = {
            width = function(s) return #s end,
            fit = function(s, width)
              if #s <= width then return s end
              return s:sub(1, width - 1) .. "…"
            end,
          },
          notify = __smelt_notify_stub(nil, nil),
          reg = { new = function(fn) return { remove = fn } end },
          build = { display = "test" },
          timer = {
            after = function(ms, fn)
              local timer = { ms = ms, fn = fn, removed = false }
              timers[#timers + 1] = timer
              return { remove = function() timer.removed = true end }
            end,
          },
          paint = {
            new = function()
              return {
                on = function(_, event, handler)
                  paint_handlers[event] = handler
                end,
                invalidate = function() end,
              }
            end,
          },
          terminal = { size = function() return { width = 80, height = 24 } end },
          ui = {
            vbox = function(items) return items end,
            leaf = function(target, opts) return { target = target, opts = opts } end,
          },
          buf = {
            new = function()
              return {
                set_lines = function(_, lines) banner_lines = lines end,
                clear_ns = function() end,
                mark = function() end,
              }
            end,
          },
          win = {
            new = function() return {} end,
          },
          overlay = { new = function() return { close = function() end } end },
          ns = function(name) return name end,
          transcript = {
            is_empty = function() return true end,
            win = {
              rect = function() return { width = banner_width, height = 100 } end,
              on = function(_, event, fn) if event == "resized" then banner_resize = fn end end,
              decorate = function(_, opts)
                banner_layout = opts.layout
                return { close = function() end }
              end,
            },
          },
          events = {
            on = function(name, fn)
              if name == "ready" then fn({ kind = LAUNCH and "launch" or "reload" }) end
            end,
          },
          signal = __smelt_signal_stub({}, {}),
        }
        "#
        .replace("LAUNCH", &launch.to_string()),
    )
    .exec()
    .expect("install fake smelt api");

    install_source_registry(lua);
    let loader_src = BANNER_LUA.to_string();
    let loader = lua
        .create_function(move |lua, ()| lua.load(&loader_src).eval::<mlua::Value>())
        .expect("banner loader");
    let package: mlua::Table = lua.globals().get("package").expect("package table");
    let preload: mlua::Table = package.get("preload").expect("preload table");
    preload
        .set("smelt.banner", loader)
        .expect("install banner preload");

    lua.load(BANNER_PLUGIN_LUA)
        .exec()
        .expect("load banner plugin");
}

#[test]
fn banner_labels_stay_single_line_with_ellipsis_across_resizes() {
    let lua = mlua::Lua::new();
    load_banner_plugin(&lua, false);
    lua.load(
        r#"
        smelt.banner.source("upgrade", function() return string.rep("v", 100) end)
        smelt.banner.refresh()
        assert(banner_layout[2][1].opts.size[1] == 64)
        assert(banner_lines[2] == string.rep("v", 63) .. "…")

        banner_width = 30
        banner_resize()
        assert(banner_layout[2][1].opts.size[1] == 30)
        assert(banner_lines[2] == string.rep("v", 29) .. "…")

        banner_width = 80
        banner_resize()
        assert(banner_lines[2] == string.rep("v", 63) .. "…")

        local replacement = smelt.banner.source("upgrade", function() return "update ready" end)
        smelt.banner.refresh()
        assert(banner_lines[2]:match("^ *update ready$") ~= nil)
        assert(#banner_lines == 2)
        replacement:remove()
        smelt.banner.refresh()
        assert(banner_lines[2] == string.rep("v", 63) .. "…")
        "#,
    )
    .exec()
    .expect("render bounded banner labels");
}

#[test]
fn banner_press_resumes_existing_animation_instead_of_reseeding() {
    // The test inspects a Lua closure upvalue via the standard debug library.
    // It runs only trusted in-repo Lua fixtures in an isolated VM.
    let lua = unsafe { mlua::Lua::unsafe_new() };
    load_banner_plugin(&lua, false);
    let (first_tick, second_tick): (i64, i64) = lua
        .load(
            r#"
            local press = assert(paint_handlers.press)
            local release = assert(paint_handlers.release)
            local function state_for(fn)
              for i = 1, 20 do
                local name, value = debug.getupvalue(fn, i)
                if name == "state" then return value end
              end
              error("state upvalue not found")
            end
            press()
            local state = state_for(press)
            local first = state.sim.tick
            release()
            press()
            return first, state.sim.tick
            "#,
        )
        .eval()
        .expect("drive banner handlers");

    assert_eq!(first_tick, 1);
    assert_eq!(second_tick, 2);
}

#[test]
fn banner_ignites_on_launch_from_a_visible_first_frame_into_the_resting_fire() {
    let lua = unsafe { mlua::Lua::unsafe_new() };
    load_banner_plugin(&lua, true);
    let (first_ink, first_upper_ink, final_ink, frames, matches_logo): (i64, i64, i64, i64, bool) =
        lua.load(
            r#"
            local function state_for(fn)
              for i = 1, 20 do
                local name, value = debug.getupvalue(fn, i)
                if name == "state" then return value end
              end
              error("state upvalue not found")
            end
            local state = state_for(paint_handlers.press)
            local fire = require("smelt.banner").FIRE_PIXELS
            local top_pad = #state.fire_pixels - #fire
            local function ink(rows, last)
              local n = 0
              for y = 1, last or #rows do
                n = n + #rows[y]:gsub("%.", "")
              end
              return n
            end
            local base = #state.fire_pixels - 2
            local first_ink = ink(state.fire_pixels)
            local first_upper_ink = ink(state.fire_pixels, base - 1)
            local frames = 1
            while state.sim do
              local timer = table.remove(timers)
              assert(timer and not timer.removed, "animation timer missing")
              timer.fn()
              frames = frames + 1
              assert(not state.held, "fire must not read as a held press")
            end
            local matches_logo = true
            for y, row in ipairs(state.fire_pixels) do
              local want = fire[y - top_pad] or string.rep(".", #row)
              if row ~= want then matches_logo = false end
            end
            return first_ink, first_upper_ink, ink(state.fire_pixels), frames, matches_logo
            "#,
        )
        .eval()
        .expect("drive launch ignition");

    assert!(first_ink > 0, "the first frame already shows the spark");
    assert_eq!(
        first_upper_ink, 0,
        "the spark starts at the base of the flame"
    );
    assert!(first_ink < final_ink);
    assert!(
        (8..=16).contains(&frames),
        "ignition should be brief: {frames}"
    );
    assert!(matches_logo);
}

#[test]
fn banner_does_not_burn_on_reload() {
    let lua = unsafe { mlua::Lua::unsafe_new() };
    load_banner_plugin(&lua, false);
    let timer_count: i64 = lua.load("return #timers").eval().expect("count timers");

    assert_eq!(timer_count, 0);
}

#[test]
fn banner_press_while_igniting_takes_over_with_a_held_fire() {
    let lua = unsafe { mlua::Lua::unsafe_new() };
    load_banner_plugin(&lua, true);
    let (igniting, held, ignite_cleared): (bool, bool, bool) = lua
        .load(
            r#"
            local function state_for(fn)
              for i = 1, 20 do
                local name, value = debug.getupvalue(fn, i)
                if name == "state" then return value end
              end
              error("state upvalue not found")
            end
            local state = state_for(paint_handlers.press)
            local igniting = state.sim.ignite == 1
            paint_handlers.press()
            return igniting, state.held, state.sim.ignite == nil
            "#,
        )
        .eval()
        .expect("press while igniting");

    assert!(igniting);
    assert!(held);
    assert!(ignite_cleared);
}

#[test]
fn banner_ignition_frames_are_faster_than_a_held_press() {
    let lua = unsafe { mlua::Lua::unsafe_new() };
    load_banner_plugin(&lua, true);
    let (ignite_ms, press_ms): (i64, i64) = lua
        .load(
            r#"
            local ignite_ms = timers[#timers].ms
            paint_handlers.press()
            return ignite_ms, timers[#timers].ms
            "#,
        )
        .eval()
        .expect("read frame delays");

    assert!(ignite_ms < press_ms);
}

#[test]
fn banner_ignition_calms_into_the_logo_without_a_final_pop() {
    let lua = unsafe { mlua::Lua::unsafe_new() };
    load_banner_plugin(&lua, true);
    let (peak_change, last_change, first_delay, last_delay): (i64, i64, i64, i64) = lua
        .load(
            r#"
            local function state_for(fn)
              for i = 1, 20 do
                local name, value = debug.getupvalue(fn, i)
                if name == "state" then return value end
              end
              error("state upvalue not found")
            end
            local state = state_for(paint_handlers.press)
            local function diff(a, b)
              local n = 0
              for y = 1, #a do
                for x = 1, #a[y] do
                  if a[y]:byte(x) ~= b[y]:byte(x) then n = n + 1 end
                end
              end
              return n
            end
            local first_delay, last_delay = timers[#timers].ms, 0
            local prev = state.fire_pixels
            local peak, last = 0, 0
            while state.sim do
              last_delay = timers[#timers].ms
              table.remove(timers).fn()
              last = diff(prev, state.fire_pixels)
              peak = math.max(peak, last)
              prev = state.fire_pixels
            end
            return peak, last, first_delay, last_delay
            "#,
        )
        .eval()
        .expect("measure ignition smoothness");

    assert!(
        last_change * 2 < peak_change,
        "the last step should be far smaller than the biggest: {last_change} vs {peak_change}"
    );
    assert!(last_change <= 10, "no sharp snap at the end: {last_change}");
    assert!(
        last_delay > first_delay,
        "frames should slow as the fire settles"
    );
}

#[test]
fn scroll_pills_use_committed_transcript_views() {
    assert!(
        SCROLL_PILLS_LUA.contains("smelt.transcript.watch_view(refresh)"),
        "scroll pills should observe one committed transcript view"
    );
    assert!(
        SCROLL_PILLS_LUA.contains("view:previous_block({ role = \"user\" })"),
        "top scroll pill should navigate from the committed view"
    );
    assert!(
        include_str!("../../../runtime/lua/smelt/scroll_pills.lua")
            .contains("smelt.transcript.reveal(ctx.state.target"),
        "top scroll pill should reveal an opaque semantic target"
    );
    assert!(
        include_str!("../../../runtime/lua/smelt/scroll_pills.lua")
            .contains("smelt.transcript.follow_tail()"),
        "bottom scroll pill should use the semantic tail command"
    );
    assert!(!SCROLL_PILLS_LUA.contains("signal.on("));
    assert!(!SCROLL_PILLS_LUA.contains("transcript_navigation_generation"));
    assert!(!SCROLL_PILLS_LUA.contains(":set_scroll("));
}

fn install_scroll_pills_fixture(lua: &mlua::Lua) {
    install_explicit_api_fixtures(lua);
    lua.load(
        r#"
        local active = {}
        local event_handlers = {}
        local handlers = {}
        local win_handlers = {}
        local blocks = {}
        local previous_block_calls = 0
        local previous_block_role = nil
        local row_lookup_calls = 0
        local revealed_block = nil
        local top_inset = nil
        local view_handler = nil
        local transcript_win = {}
        local view = {
          window = transcript_win,
          viewport = {
            width = 30,
            height = 5,
            content_width = 29,
            scrollable = true,
            following_tail = false,
            at_top = false,
            at_bottom = false,
          },
          focused = true,
          cursor = { viewport_row = 4 },
        }
        function view:previous_block(opts)
          previous_block_calls = previous_block_calls + 1
          local role = opts and opts.role or nil
          previous_block_role = role
          for i = #blocks, 1, -1 do
            local block = blocks[i]
            if role == nil or block.role == role then return block end
          end
          return nil
        end

        smelt = {
          ns = function(name) return name end,
          style = __smelt_style_stub(),
          reg = { new = function(fn) return { remove = fn } end },
          text = {
            width = function(text) return #text end,
            fit = function(text) return text end,
          },
          buf = {
            new = function()
              return {
                set_lines = function() end,
                clear_ns = function() end,
                mark = function() end,
              }
            end,
          },
          win = {
            new = function(_, opts)
              local name = opts and opts.name or "win"
              return {
                on = function(_, event, fn)
                  win_handlers[name] = win_handlers[name] or {}
                  win_handlers[name][event] = fn
                  handlers[event] = fn
                  return { remove = function() end }
                end,
                close = function() end,
                set_renderer = function() end,
                invalidate = function() end,
              }
            end,
          },
          overlay = {
            new = function(opts)
              active[opts.name] = (active[opts.name] or 0) + 1
              local name = opts.name
              return {
                close = function()
                  active[name] = math.max((active[name] or 0) - 1, 0)
                end,
                rect = function() return { height = 1 } end,
              }
            end,
          },
          terminal = { size = function() return { width = 30, height = 5 } end },
          ui = {
            leaf = function() return {} end,
            invalidate = function() end,
            sizer = function() return { set_size = function() end } end,
          },
          transcript = {
            top_inset = function(rows) top_inset = rows end,
            watch_view = function(fn)
              view_handler = fn
              fn(view)
              return { remove = function() end }
            end,
            reveal = function(target, opts)
              revealed_block = {
                block_id = target.block_id,
                align = opts and opts.align or nil,
                top_padding = opts and opts.top_padding or nil,
                move_cursor = opts and opts.move_cursor or nil,
              }
              return true
            end,
            follow_tail = function()
              view.viewport.following_tail = true
              view.viewport.at_bottom = true
              if view_handler then view_handler(view) end
            end,
            block_before_or_at_row = function()
              row_lookup_calls = row_lookup_calls + 1
              error("scroll pill should not route semantic navigation through row lookup")
            end,
          },
          events = {
            on = function(name, fn) event_handlers[name] = fn end,
          },
        }

        function __active(name) return (active[name] or 0) > 0 end
        function __set_cursor(row) view.cursor = { viewport_row = row - 10 } end
        function __set_focus(value) view.focused = value == "transcript" end
        function __set_blocks(value) blocks = value end
        function __set_scroll(value)
          view.viewport.height = value.viewport
          view.viewport.scrollable = value.overflow
          view.viewport.following_tail = value.follow
          view.viewport.at_top = value.at_top
          view.viewport.at_bottom = value.at_bottom
        end
        function __previous_block_calls() return previous_block_calls end
        function __previous_block_role() return previous_block_role end
        function __row_lookup_calls() return row_lookup_calls end
        function __revealed_block() return revealed_block end
        function __top_inset() return top_inset end
        function __event(name)
          if name == "scrolled" or name == "focus" or name == "blur" then
            assert(view_handler, "view_handler")(view)
          else
            assert(handlers[name], name)({ button = "left" })
          end
        end
        function __win_event(win, event) assert(win_handlers[win] and win_handlers[win][event], win .. ":" .. event)({ button = "left" }) end
        function __publish() assert(view_handler, "view_handler")(view) end
        "#,
    )
    .exec()
    .expect("install fake smelt api");

    install_source_registry(lua);
    let bars = lua
        .load(BAR_LUA)
        .eval::<mlua::Table>()
        .expect("load shared bars");
    lua.globals()
        .get::<mlua::Table>("package")
        .unwrap()
        .get::<mlua::Table>("loaded")
        .unwrap()
        .set("smelt._bar", bars)
        .unwrap();
    lua.load(include_str!("../../../runtime/lua/smelt/scroll_pills.lua"))
        .exec()
        .expect("install pill presentation slots");
    lua.load(SCROLL_PILLS_LUA)
        .exec()
        .expect("load scroll pills plugin");
}

#[test]
fn scroll_pills_hide_when_transcript_cursor_is_under_them() {
    let lua = mlua::Lua::new();
    install_scroll_pills_fixture(&lua);

    let bottom_under_cursor: bool = lua
        .load(r#"return __active("smelt.scroll_pills.bottom")"#)
        .eval()
        .expect("read bottom overlay state");
    assert!(!bottom_under_cursor);

    let (
        top_under_cursor,
        top_after_cursor_move,
        previous_block_calls,
        previous_block_role,
        row_lookup_calls,
        revealed_block_id,
        reveal_align,
        reveal_top_padding,
        top_inset,
        reveal_moves_cursor,
    ): (
        bool,
        bool,
        i64,
        String,
        i64,
        i64,
        String,
        Option<i64>,
        i64,
        bool,
    ) = lua
        .load(
            r#"
            __set_blocks({ { block_id = 1, role = "user", first_line = "previous message" } })
            __set_cursor(10)
            __event("scrolled")
            local under = __active("smelt.scroll_pills.top")
            __set_cursor(11)
            __publish("cursor_pos")
            __event("press")
            local revealed = __revealed_block()
            return under,
              __active("smelt.scroll_pills.top"),
              __previous_block_calls(),
              __previous_block_role(),
              __row_lookup_calls(),
              revealed.block_id,
              revealed.align,
              revealed.top_padding,
              __top_inset(),
              revealed.move_cursor
            "#,
        )
        .eval()
        .expect("drive top pill refresh");
    assert!(!top_under_cursor);
    assert!(top_after_cursor_move);
    assert!(previous_block_calls > 0);
    assert_eq!(previous_block_role, "user");
    assert_eq!(row_lookup_calls, 0);
    assert_eq!(revealed_block_id, 1);
    assert_eq!(reveal_align, "top");
    assert_eq!(reveal_top_padding, None, "the reveal pads by the top inset");
    assert_eq!(top_inset, 1, "the pill reserves its row");
    assert!(!reveal_moves_cursor);

    let (bottom_after_blur, bottom_after_focus): (bool, bool) = lua
        .load(
            r#"
            __set_cursor(14)
            __event("scrolled")
            __set_focus("prompt")
            __event("blur")
            local after_blur = __active("smelt.scroll_pills.bottom")
            __set_focus("transcript")
            __event("focus")
            return after_blur, __active("smelt.scroll_pills.bottom")
            "#,
        )
        .eval()
        .expect("drive bottom pill focus refresh");
    assert!(bottom_after_blur);
    assert!(!bottom_after_focus);

    let (top_before_bottom_press, bottom_after_bottom_press, top_after_bottom_press): (
        bool,
        bool,
        bool,
    ) = lua
        .load(
            r#"
            local top_before = __active("smelt.scroll_pills.top")
            __win_event("smelt.scroll_pills.bottom.win", "press")
            return top_before,
              __active("smelt.scroll_pills.bottom"),
              __active("smelt.scroll_pills.top")
            "#,
        )
        .eval()
        .expect("press bottom pill");
    assert!(top_before_bottom_press);
    assert!(!bottom_after_bottom_press);
    assert!(top_after_bottom_press);
}

#[test]
fn scroll_pills_refresh_top_on_committed_view_change() {
    let lua = mlua::Lua::new();
    install_scroll_pills_fixture(&lua);

    let top_after_history_append: bool = lua
        .load(
            r#"
            __set_cursor(11)
            __set_blocks({ { block_id = 2, role = "user", first_line = "new previous" } })
            __publish()
            return __active("smelt.scroll_pills.top")
            "#,
        )
        .eval()
        .expect("drive committed-view top pill");
    assert!(top_after_history_append);
}

#[test]
fn scroll_pills_hide_top_at_document_start() {
    let lua = mlua::Lua::new();
    install_scroll_pills_fixture(&lua);

    let top_at_document_start: bool = lua
        .load(
            r#"
            __set_blocks({ { block_id = 1, role = "user", first_line = "first message" } })
            __set_scroll({
              viewport = 5,
              overflow = true,
              follow = false,
              at_top = true,
              at_bottom = false,
            })
            __publish()
            return __active("smelt.scroll_pills.top")
            "#,
        )
        .eval()
        .expect("drive document-start top pill refresh");
    assert!(!top_at_document_start);
}

#[test]
fn scroll_pills_hide_bottom_when_already_at_bottom() {
    let lua = mlua::Lua::new();
    install_scroll_pills_fixture(&lua);

    let bottom_at_bottom_without_follow: bool = lua
        .load(
            r#"
            __set_focus("prompt")
            __set_cursor(12)
            __set_scroll({
              top = 25,
              viewport = 5,
              total = 30,
              max = 25,
              overflow = true,
              follow = false,
              at_top = false,
              at_bottom = true,
              needs_tail_repin = false,
            })
            __event("scrolled")
            return __active("smelt.scroll_pills.bottom")
            "#,
        )
        .eval()
        .expect("drive at-bottom pinned bottom pill refresh");
    assert!(!bottom_at_bottom_without_follow);
}

#[test]
fn scroll_pills_hide_bottom_while_transcript_follows_tail() {
    let lua = mlua::Lua::new();
    install_scroll_pills_fixture(&lua);

    let bottom_while_following_tail: bool = lua
        .load(
            r#"
            __set_focus("prompt")
            __set_cursor(12)
            __set_scroll({
              viewport = 5,
              overflow = true,
              follow = true,
              at_top = false,
              at_bottom = false,
            })
            __publish()
            return __active("smelt.scroll_pills.bottom")
            "#,
        )
        .eval()
        .expect("drive following-tail bottom pill refresh");
    assert!(
        !bottom_while_following_tail,
        "tail-follow is already the action performed by the bottom pill"
    );
}

#[test]
fn turn_notifications_are_disabled_by_default() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local handlers = {}
        smelt = {
          settings = {},
          events = { on = function(name, fn) handlers[name] = fn end },
          signal = __smelt_signal_stub({}, {}),
          session = {
            info = function() return { title = "", slug = "" } end,
          },
          terminal = {
            info = function() return { term_program = "WezTerm", tmux = false } end,
            bell = function() _G.bell_count = (_G.bell_count or 0) + 1; return true end,
            osc9_notify = function(message, opts) _G.osc9 = { message = message, opts = opts }; return true end,
          },
          text = { truncate = function(s) return s end },
        }
        _G.handlers = handlers
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    install_notifications_preload(&lua);
    lua.load(TURN_NOTIFICATIONS_LUA)
        .exec()
        .expect("load turn notifications plugin");

    let (bell_count, osc9_present, notifications_type): (i64, bool, String) = lua
        .load(
            r#"
            handlers.turn_end({ cancelled = false })
            return _G.bell_count or 0, _G.osc9 ~= nil, type(smelt.settings.notifications)
            "#,
        )
        .eval()
        .expect("fire turn_end");

    assert_eq!(bell_count, 0);
    assert!(!osc9_present);
    assert_eq!(notifications_type, "nil");
}

#[test]
fn turn_notifications_choose_osc9_for_supported_terminals() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local handlers = {}
        smelt = {
          settings = { notifications = { turn_end = true } },
          events = { on = function(name, fn) handlers[name] = fn end },
          signal = __smelt_signal_stub({}, { task_label = "task-1" }),
          session = {
            info = function() return { title = "Session title", slug = "slug" } end,
          },
          terminal = {
            info = function() return { term_program = "WezTerm", tmux = true } end,
            bell = function() _G.bell_count = (_G.bell_count or 0) + 1; return true end,
            osc9_notify = function(message, opts) _G.osc9 = { message = message, opts = opts }; return true end,
          },
          text = { truncate = function(s) return s end },
        }
        _G.handlers = handlers
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    install_notifications_preload(&lua);
    lua.load(TURN_NOTIFICATIONS_LUA)
        .exec()
        .expect("load turn notifications plugin");

    let (message, dcs_passthrough, bell_count): (String, bool, i64) = lua
        .load(
            r#"
            handlers.turn_end({ cancelled = false })
            return _G.osc9.message, _G.osc9.opts.dcs_passthrough, _G.bell_count or 0
            "#,
        )
        .eval()
        .expect("fire turn_end");

    assert_eq!(message, "smelt turn complete: Session title");
    assert!(dcs_passthrough);
    assert_eq!(bell_count, 0);
}

#[test]
fn turn_notifications_support_one_shot_and_session_overrides() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local handlers = {}
        smelt = {
          settings = { notifications = { turn_end = false } },
          events = { on = function(name, fn) handlers[name] = fn end },
          signal = __smelt_signal_stub({}, {}),
          session = {
            info = function() return { title = "", slug = "" } end,
          },
          terminal = {
            info = function() return { term_program = "WezTerm", tmux = false } end,
            bell = function() _G.bell_count = (_G.bell_count or 0) + 1; return true end,
            osc9_notify = function(message, opts) _G.osc9_count = (_G.osc9_count or 0) + 1; return true end,
          },
          text = { truncate = function(s) return s end },
        }
        _G.handlers = handlers
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    install_notifications_preload(&lua);
    lua.load(TURN_NOTIFICATIONS_LUA)
        .exec()
        .expect("load turn notifications plugin");

    let (before, first, second, suppressed, third, cleared): (i64, i64, i64, bool, i64, bool) = lua
        .load(
            r#"
            handlers.turn_end({ cancelled = false })
            before = _G.osc9_count or 0
            smelt.notifications.enable_once()
            handlers.turn_end({ cancelled = false })
            first = _G.osc9_count or 0
            handlers.turn_end({ cancelled = false })
            second = _G.osc9_count or 0
            smelt.notifications.enable_session()
            handlers.turn_end({ cancelled = false })
            third = _G.osc9_count or 0
            smelt.notifications.disable_session()
            suppressed = smelt.notifications.status().suppressed
            smelt.notifications.clear_session()
            return before, first, second, suppressed, third, smelt.notifications.status().enabled
            "#,
        )
        .eval()
        .expect("fire turn_end");

    assert_eq!(before, 0);
    assert_eq!(first, 1);
    assert_eq!(second, 1);
    assert!(suppressed);
    assert_eq!(third, 2);
    assert!(!cleared);
}

#[test]
fn notify_command_controls_transient_notifications() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local notices = {}
        local errors = {}
        smelt = {
          __commands = {},
          __notices = notices,
          __errors = errors,
          cmd = { register = function(name, fn, opts) smelt.__commands[name] = { fn = fn, opts = opts } end },
          notify = __smelt_notify_stub(notices, errors),
          settings = { notifications = { turn_end = true } },
          terminal = {
            info = function() return { term_program = "WezTerm", tmux = false } end,
            bell = function() return true end,
            osc9_notify = function() return true end,
          },
        }
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    install_notifications_preload(&lua);
    lua.load(NOTIFY_COMMAND_LUA)
        .exec()
        .expect("load notify command");

    let (once, session, suppressed, cleared, desc, err): (bool, bool, bool, String, String, String) = lua
        .load(
            r#"
            smelt.__commands.notify.fn()
            once = smelt.notifications.status().once
            smelt.__commands.notify.fn("on")
            session = smelt.notifications.status().session
            smelt.__commands.notify.fn("off")
            suppressed = smelt.notifications.status().suppressed
            smelt.__commands.notify.fn("clear")
            cleared = smelt.notifications.status().mode
            smelt.__commands.notify.fn("bad")
            return once, session, suppressed, cleared, smelt.__commands.notify.opts.desc, smelt.__errors[1] or ""
            "#,
        )
        .eval()
        .expect("run notify command");

    assert!(once);
    assert!(session);
    assert!(suppressed);
    assert_eq!(cleared, "config");
    assert_eq!(desc, "override turn-end notifications for this session");
    assert_eq!(err, "usage: /notify [once|on|off|clear|status]");
}

#[test]
fn turn_notifications_session_override_can_suppress_config() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local handlers = {}
        smelt = {
          settings = { notifications = { turn_end = true } },
          events = { on = function(name, fn) handlers[name] = fn end },
          signal = __smelt_signal_stub({}, {}),
          session = {
            info = function() return { title = "", slug = "" } end,
          },
          terminal = {
            info = function() return { term_program = "WezTerm", tmux = false } end,
            bell = function() _G.bell_count = (_G.bell_count or 0) + 1; return true end,
            osc9_notify = function() _G.osc9_count = (_G.osc9_count or 0) + 1; return true end,
          },
          text = { truncate = function(s) return s end },
        }
        _G.handlers = handlers
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    install_notifications_preload(&lua);
    lua.load(TURN_NOTIFICATIONS_LUA)
        .exec()
        .expect("load turn notifications plugin");

    let (first, suppressed, once, cleared): (i64, i64, i64, i64) = lua
        .load(
            r#"
            handlers.turn_end({ cancelled = false })
            first = _G.osc9_count or 0
            smelt.notifications.disable_session()
            handlers.turn_end({ cancelled = false })
            suppressed = _G.osc9_count or 0
            smelt.notifications.enable_once()
            handlers.turn_end({ cancelled = false })
            once = _G.osc9_count or 0
            smelt.notifications.clear()
            handlers.turn_end({ cancelled = false })
            cleared = _G.osc9_count or 0
            return first, suppressed, once, cleared
            "#,
        )
        .eval()
        .expect("fire turn_end");

    assert_eq!(first, 1);
    assert_eq!(suppressed, 1);
    assert_eq!(once, 2);
    assert_eq!(cleared, 3);
}

#[test]
fn turn_notifications_fall_back_to_bel_and_skip_cancelled_or_retrying_turns() {
    let lua = mlua::Lua::new();
    install_explicit_api_fixtures(&lua);
    lua.load(
        r#"
        local handlers = {}
        smelt = {
          settings = { notifications = { turn_end = true } },
          events = { on = function(name, fn) handlers[name] = fn end },
          signal = __smelt_signal_stub({}, {}),
          session = {
            info = function() return { title = "", slug = "" } end,
          },
          terminal = {
            info = function() return { term = "vt100", tmux = false } end,
            bell = function() _G.bell_count = (_G.bell_count or 0) + 1; return true end,
            osc9_notify = function() _G.osc9_count = (_G.osc9_count or 0) + 1; return true end,
          },
          text = { truncate = function(s) return s end },
        }
        _G.handlers = handlers
        "#,
    )
    .exec()
    .expect("install fake smelt api");
    install_notifications_preload(&lua);
    lua.load(TURN_NOTIFICATIONS_LUA)
        .exec()
        .expect("load turn notifications plugin");

    let (bell_count, osc9_count): (i64, i64) = lua
        .load(
            r#"
            handlers.turn_end({ cancelled = true })
            handlers.turn_end({ retry_at_ms = 123 })
            handlers.turn_end({ continuation_token = 9 })
            handlers.turn_end({ cancelled = false })
            return _G.bell_count or 0, _G.osc9_count or 0
            "#,
        )
        .eval()
        .expect("fire turn_end");

    assert_eq!(bell_count, 2);
    assert_eq!(osc9_count, 0);
}
