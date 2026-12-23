//! Subscription usage and reset stories.

use crate::app_story;

app_story!(centered_modal_action_buttons, |ctx| {
    ctx.set_viewport(60, 16);
    ctx.run_lua(
        r#"
        require("smelt.modal").open({
          title = "usage limit reset",
          lines = {
            { { text = "Redeem one Codex usage limit reset credit?", style = { fg = "SmeltAccent", bold = true } } },
            { { text = "This spends one available reset credit.", style = { fg = "Comment" } } },
            { { text = "Available resets: ", style = { fg = "Comment" } }, { text = "2" } },
          },
          actions = {
            { label = "Use a reset", value = "redeem" },
            { label = "Cancel", value = "cancel" },
          },
        })
        "#,
    );
    ctx.assert_snapshot();
});

app_story!(centered_modal_selected_option_inverted_bg, |ctx| {
    ctx.set_viewport(60, 16);
    ctx.run_lua(
        r#"
        require("smelt.modal").open({
          title = "modal buttons",
          selected = 2,
          lines = {
            { { text = "Selected actions invert their button background.", style = { fg = "SmeltAccent", bold = true } } },
            { { text = "Other buttons use a subtle background fill.", style = { fg = "Comment" } } },
          },
          actions = {
            { label = "Back", value = "back" },
            { label = "Inverted", value = "invert" },
            { label = "Next", value = "next" },
          },
        })
        "#,
    );
    ctx.assert_snapshot();
});

app_story!(usage_claude_refresh_failure, |ctx| {
    ctx.set_viewport(76, 28);
    ctx.run_lua(
        r#"
        smelt.model.capabilities = function() return { provider_type = "claude-code" } end
        smelt.model.pricing = function() return { source = "none" } end
        smelt.auth.usage_scope = function() return nil end
        local calls = 0
        smelt.auth.managed_usage = function(provider)
          assert(provider == "claude-code")
          calls = calls + 1
          if calls > 1 then return nil, "usage unavailable - check your connection" end
          return { limits = {
            { label = "5h limit", used = 42, limit = 100, reset_at_ms = 1893456000000 },
            { label = "7d limit", used = 18, limit = 100 },
          } }
        end
        "#,
    );
    ctx.run_lua(include_str!("../../usage_fixture.lua"));
    ctx.run_command("usage");
    ctx.assert_snapshot_named("fresh");
    ctx.press_enter();
    ctx.assert_snapshot_named("refresh_failed");
});

app_story!(usage_codex_reset_action_available, |ctx| {
    ctx.set_viewport(76, 28);
    ctx.run_lua(
        r#"
        local primary_reset = 1893456000000 -- 2030-01-01 00:00:00 UTC
        local secondary_reset = 1893459600000 -- 2030-01-01 01:00:00 UTC
        smelt.model.capabilities = function() return { provider_type = "codex" } end
        smelt.model.pricing = function()
          return { input = 0, output = 0, cache_read = 0, cache_write = 0, source = "none" }
        end
        smelt.auth.usage_scope = function() return "storybook" end
        smelt.auth.managed_usage = function(provider)
          assert(provider == "codex")
          return {
            plan = "plus", credits = "12",
            reset_credits = { count = 2, inventory = {
              { expires_at_ms = smelt.time.parse_iso8601("2030-01-31T20:08:39Z") },
              { expires_at_ms = smelt.time.parse_iso8601("2030-01-31T21:08:39Z") },
            } },
            limits = {
              { label = "5h limit", used = 82, limit = 100, reset_at_ms = primary_reset },
              { label = "7d limit", used = 45, limit = 100, reset_at_ms = secondary_reset },
            },
          }
        end
        "#,
    );
    ctx.run_lua(include_str!("../../usage_fixture.lua"));
    ctx.run_command("usage");
    ctx.press_enter();
    ctx.assert_snapshot();
});

app_story!(usage_codex_redeemed_notification_after_close, |ctx| {
    ctx.set_viewport(76, 20);
    ctx.run_lua(
        r#"
        smelt.model.capabilities = function() return { provider_type = "codex" } end
        smelt.model.pricing = function() return { source = "none" } end
        smelt.auth.usage_scope = function() return "storybook-redeem" end
        local redeemed = false
        smelt.auth.managed_usage = function()
          return {
            reset_credits = { count = redeemed and 0 or 1 },
            limits = { { label = "5h limit", used = redeemed and 0 or 100, limit = 100 } },
          }
        end
        smelt.auth.redeem_usage_reset = function()
          redeemed = true
          return "Redeemed reset credit. Reset 1 usage window."
        end
        "#,
    );
    ctx.run_lua(include_str!("../../usage_fixture.lua"));
    ctx.run_command("usage");
    ctx.press_char('j');
    ctx.press_enter();
    ctx.press_enter();
    ctx.press_char('q');
    ctx.assert_snapshot_named("closed");
});

app_story!(usage_codex_reset_expiry_groups, |ctx| {
    ctx.set_viewport(76, 30);
    ctx.run_lua(
        r#"
        local primary_reset = 1893456000000 -- 2030-01-01 00:00:00 UTC
        smelt.model.capabilities = function() return { provider_type = "codex" } end
        smelt.model.pricing = function()
          return { input = 0, output = 0, cache_read = 0, cache_write = 0, source = "none" }
        end
        smelt.auth.usage_scope = function() return "storybook" end
        smelt.auth.managed_usage = function(provider)
          assert(provider == "codex")
          return {
            plan = "plus",
            reset_credits = { count = 3, inventory = {
              { expires_at_ms = smelt.time.parse_iso8601("2030-07-31T20:08:39Z") },
              { expires_at_ms = smelt.time.parse_iso8601("2030-07-31T21:08:39Z") },
              { expires_at_ms = smelt.time.parse_iso8601("2030-08-07T12:00:00Z") },
            } },
            limits = { { label = "5h limit", used = 82, limit = 100, reset_at_ms = primary_reset } },
          }
        end
        "#,
    );
    ctx.run_lua(include_str!("../../usage_fixture.lua"));
    ctx.run_command("usage");
    ctx.press_enter();
    ctx.assert_snapshot();
});

app_story!(usage_codex_reset_action_unavailable, |ctx| {
    ctx.set_viewport(76, 28);
    ctx.run_lua(
        r#"
        local primary_reset = 1893456000000 -- 2030-01-01 00:00:00 UTC
        local secondary_reset = 1893459600000 -- 2030-01-01 01:00:00 UTC
        smelt.model.capabilities = function() return { provider_type = "codex" } end
        smelt.model.pricing = function()
          return { input = 0, output = 0, cache_read = 0, cache_write = 0, source = "none" }
        end
        smelt.auth.usage_scope = function() return "storybook" end
        smelt.auth.managed_usage = function(provider)
          assert(provider == "codex")
          return {
            plan = "plus", credits = "12", reset_credits = { count = 0 },
            limits = {
              { label = "5h limit", used = 82, limit = 100, reset_at_ms = primary_reset },
              { label = "7d limit", used = 45, limit = 100, reset_at_ms = secondary_reset },
            },
          }
        end
        "#,
    );
    ctx.run_lua(include_str!("../../usage_fixture.lua"));
    ctx.run_command("usage");
    ctx.press_enter();
    ctx.assert_snapshot();

    ctx.press_char('j');
    ctx.press_enter();
    ctx.assert_snapshot_named("disabled_not_selected");

    ctx.press_char('q');
    ctx.assert_snapshot_named("closed_by_q");
});

app_story!(usage_claude_reset_options, |ctx| {
    ctx.set_viewport(76, 30);
    ctx.run_lua(
        r#"
        smelt.model.capabilities = function() return { provider_type = "claude-code" } end
        smelt.model.pricing = function() return { source = "none" } end
        smelt.auth.usage_scope = function() return "storybook-claude" end
        local expires = smelt.time.parse_iso8601("2030-01-31T00:00:00Z")
        smelt.auth.managed_usage = function(provider)
          assert(provider == "claude-code")
          return {
            reset_credits = {
              count = 3,
              inventory = { {}, {}, { expires_at_ms = expires } },
              options = {
                { id = "full", label = "full usage reset", count = 2,
                  refills = "5h + 7d limits",
                  description = "Refills your 5h and 7d limits." },
                { id = "fable", label = "Fable reset", count = 1, expires_at_ms = expires,
                  refills = "Fable allowance",
                  description = "Refills your Fable allowance.\nGives back what Fable used of your 7d limit.\nIt does not reset your whole week." },
              },
            },
            limits = {
              { label = "5h limit", used = 100, limit = 100, reset_at_ms = 1893456000000 },
              { label = "7d limit", used = 64, limit = 100, reset_at_ms = 1893888000000 },
            },
          }
        end
        "#,
    );
    ctx.run_lua(include_str!("../../usage_fixture.lua"));
    ctx.run_command("usage");
    ctx.assert_snapshot();

    ctx.press_char('j');
    ctx.press_char('j');
    ctx.press_enter();
    ctx.assert_snapshot_named("confirm_fable");
});
