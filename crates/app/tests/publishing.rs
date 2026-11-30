//! Headless window tests of the publishing cards of the agent view: the inbound endpoint with its
//! ARD listing, the webhooks and the ARD registries. Real view, real engine, real settings rules.

mod common;

use bunsin_api::{ApiConnectorUpdate, EngineApi, Expected, InboundUpdate, TokenChange};
use bunsin_app::shell::Shell;
use bunsin_core::inbound::{ArdListing, InboundConfig, InboundScope, REPLY_TOOL};
use bunsin_core::settings::{ApiAuthMethod, ApiConfig, ApiService};
use bunsin_engine::OuterListener;
use common::window::{label, on_screen, open_sized, runtime, screen_texts, value, wait_until};
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AnyWindowHandle, App, Entity, TestAppContext, Window};

/// The agent view scrolls. The window holds the whole page, because a headless test cannot click
/// a control that is scrolled away.
const TALL: (f32, f32) = (1280., 3200.);
const SECRET: &str = "slack-signing-secret-window-4d1e";

fn open_agent(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    rig: &common::Rig,
) -> (AnyWindowHandle, Entity<Shell>) {
    let (window, shell) = open_sized(cx, rt, rig, TALL);
    on_screen(cx, window, |window, cx| window.click("tab-agent", cx));
    wait_until(cx, &shell, "the inbound settings", |s| {
        s.state.inbound.is_some() && s.state.inbound_status.is_some()
    });
    (window, shell)
}

fn retype(window: &mut Window, cx: &mut App, id: &'static str, text: &str) {
    window.click(id, cx);
    window.press("cmd-a", cx);
    window.input(text, cx);
}

fn wait_for_saves(cx: &mut TestAppContext, shell: &Entity<Shell>, n: u64) {
    wait_until(cx, shell, "the save result", |s| s.state.part_saves == n);
}

#[gpui_kit::test]
fn the_owner_turns_the_endpoint_on_lists_it_and_sees_why_a_catalog_leaves_it_out(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "inbound-state"), "Endpoint: off");
        assert!(label(window, "inbound-help").contains("Every answer waits for your approval"));
        // The listing fields are shown only while the listing is on.
        assert!(window.try_find("ard-publisher").is_none());
        window.click("inbound-on", cx);
        retype(
            window,
            cx,
            "inbound-description",
            "Questions about the deploy schedule.",
        );
        window.click("ard-on", cx);
    });
    on_screen(cx, window, |window, cx| {
        retype(window, cx, "ard-publisher", common::PUBLISHER);
        retype(window, cx, "ard-agent", "kim");
        window.within("ard-queries").click("input-state", cx);
        window.input("When is the next deploy?\nWho approves a release?", cx);
        assert_eq!(label(window, "inbound-changes"), "Not saved");
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 1);
    let stored = rt.block_on(rig.engine.inbound_settings("kim")).unwrap();
    assert!(stored.enabled);
    assert_eq!(stored.scope, InboundScope::Internal);
    assert_eq!(stored.title, None);
    let ard = stored.ard.clone().unwrap();
    assert_eq!((ard.publisher.as_str(), ard.agent_name.as_str()), ("acme.com", "kim"));
    assert_eq!(
        ard.representative_queries,
        ["When is the next deploy?", "Who approves a release?"]
    );
    // Turning the endpoint on added the reply rule, as a save of the settings file does.
    let rules = rt.block_on(rig.engine.permissions("kim")).unwrap().rules;
    assert!(rules.contains_key(REPLY_TOOL));
    on_screen(cx, window, |window, _| {
        assert_eq!(label(window, "inbound-result"), "Saved");
        assert_eq!(label(window, "inbound-changes"), "");
        assert_eq!(label(window, "inbound-state"), "Endpoint: on, internal listener only");
        assert_eq!(label(window, "ard-identifier"), "urn:air:acme.com:kim");
        // No listener for callers runs, so the catalogs leave the entry out, and the window says why.
        assert_eq!(
            label(window, "ard-listed"),
            "ARD listing (application/mcp-server-card+json): not in any catalog"
        );
        assert_eq!(
            label(window, "ard-refused-0"),
            "Left out: no listener for callers serves the endpoint of this profile"
        );
    });

    // The server starts its internal listener. The next refresh shows the addresses and the listing.
    rig.engine.add_outer_listener(OuterListener {
        scope: InboundScope::Internal,
        url: "https://agents.acme.com".into(),
    });
    wait_until(cx, &shell, "the listing", |s| {
        s.state
            .inbound_status
            .as_ref()
            .is_some_and(|status| !status.endpoints.is_empty())
    });
    on_screen(cx, window, |window, _| {
        assert_eq!(
            label(window, "inbound-endpoint-0"),
            "internal listener\nMCP: https://agents.acme.com/agents/kim/mcp\n\
             Server card: https://agents.acme.com/agents/kim/mcp/server-card\n\
             ARD catalog: https://agents.acme.com/.well-known/ard.json"
        );
        assert_eq!(
            label(window, "ard-listed"),
            "ARD listing (application/mcp-server-card+json): in the catalog of the internal listener"
        );
        assert!(window.try_find("ard-refused-0").is_none());
        // A2A is off, so the profile has one entry.
        assert!(window.try_find("ard-listed-1").is_none());
        assert_eq!(
            label(window, "inbound-dns"),
            "_entries._agents.acme.com. 3600 IN SVCB 1 agents.acme.com."
        );
    });

    // A publisher domain that the operator does not allow is refused, and the form keeps the change.
    on_screen(cx, window, |window, cx| {
        retype(window, cx, "ard-publisher", "other.example");
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 2);
    on_screen(cx, window, |window, _| {
        assert!(
            label(window, "inbound-result").contains("--ard-publisher-domain other.example"),
            "{}",
            label(window, "inbound-result")
        );
        assert_eq!(label(window, "inbound-changes"), "Not saved");
        assert_eq!(value(window, "ard-publisher"), "other.example");
    });
    assert_eq!(rt.block_on(rig.engine.inbound_settings("kim")).unwrap(), stored);
}

#[gpui_kit::test]
fn the_owner_turns_a2a_on_and_tags_the_listing(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    rig.engine.add_outer_listener(OuterListener {
        scope: InboundScope::Internal,
        url: "https://agents.acme.com".into(),
    });
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        window.click("inbound-on", cx);
        retype(window, cx, "inbound-description", "Questions about deploys.");
        window.click("inbound-a2a", cx);
        window.click("ard-on", cx);
    });
    on_screen(cx, window, |window, cx| {
        retype(window, cx, "ard-publisher", common::PUBLISHER);
        retype(window, cx, "ard-agent", "kim");
        // Spaces around a tag and an empty item between commas do not count.
        retype(window, cx, "ard-tags", " deploys,, release calendar ");
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 1);
    let stored = rt.block_on(rig.engine.inbound_settings("kim")).unwrap();
    assert!(stored.a2a);
    assert_eq!(stored.ard.as_ref().unwrap().tags, ["deploys", "release calendar"]);
    wait_until(cx, &shell, "the A2A entry", |s| {
        s.state
            .inbound_status
            .as_ref()
            .is_some_and(|status| status.ard.len() == 2)
    });
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "inbound-result"), "Saved");
        // The loaded tags read back as the stored ones, so nothing waits to be saved.
        assert_eq!(value(window, "ard-tags"), "deploys, release calendar");
        assert_eq!(label(window, "inbound-changes"), "");
        assert_eq!(
            label(window, "inbound-endpoint-0"),
            "internal listener\nMCP: https://agents.acme.com/agents/kim/mcp\n\
             Server card: https://agents.acme.com/agents/kim/mcp/server-card\n\
             ARD catalog: https://agents.acme.com/.well-known/ard.json\n\
             A2A: https://agents.acme.com/agents/kim/a2a\n\
             Agent card: https://agents.acme.com/agents/kim/a2a/agent-card.json"
        );
        assert_eq!(label(window, "ard-identifier-1"), "urn:air:acme.com:a2a:kim");
        assert_eq!(
            label(window, "ard-listed-1"),
            "ARD listing (application/a2a-agent-card+json): in the catalog of the internal listener"
        );
        // Eleven tags are more than ARD listings take here; the server says so and keeps nothing.
        let eleven: Vec<String> = (0..11).map(|i| format!("t{i}")).collect();
        retype(window, cx, "ard-tags", &eleven.join(", "));
        window.click("inbound-a2a", cx);
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 2);
    on_screen(cx, window, |window, _| {
        assert!(
            label(window, "inbound-result").contains("at most 10 tags"),
            "{}",
            label(window, "inbound-result")
        );
        assert_eq!(label(window, "inbound-changes"), "Not saved");
    });
    assert_eq!(rt.block_on(rig.engine.inbound_settings("kim")).unwrap(), stored);
}

#[gpui_kit::test]
fn the_inbound_card_keeps_the_trust_manifest_it_does_not_show(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    // The owner set the trust manifest in the settings file. The card has no field for it.
    let manifest = serde_json::json!({"identity": "spiffe://acme.com/ns/agents/kim",
        "attestations": [{"type": "SOC2-Type2", "uri": "https://acme.com/soc2.pdf"}]});
    let inbound = InboundConfig {
        enabled: true,
        description: "Questions about deploys.".into(),
        ard: Some(ArdListing {
            publisher: common::PUBLISHER.into(),
            agent_name: "kim".into(),
            trust_manifest: Some(manifest.as_object().unwrap().clone()),
            ..ArdListing::default()
        }),
        ..InboundConfig::default()
    };
    let update = InboundUpdate {
        inbound,
        expected: Expected::Unchecked,
    };
    rt.block_on(rig.engine.set_inbound_settings("kim", update)).unwrap();
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        // The loaded settings show no change: the card counts the manifest as kept.
        assert_eq!(label(window, "inbound-changes"), "");
        assert!(!screen_texts(window).iter().any(|text| text.contains("spiffe")));
        retype(
            window,
            cx,
            "inbound-description",
            "Questions about deploys and reviews.",
        );
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 1);
    let stored = rt.block_on(rig.engine.inbound_settings("kim")).unwrap();
    assert_eq!(stored.description, "Questions about deploys and reviews.");
    assert_eq!(
        stored.ard.as_ref().unwrap().trust_manifest,
        Some(manifest.as_object().unwrap().clone())
    );
    // A listing that the owner turns off takes its manifest with it.
    on_screen(cx, window, |window, cx| {
        window.click("ard-on", cx);
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 2);
    assert_eq!(rt.block_on(rig.engine.inbound_settings("kim")).unwrap().ard, None);
}

#[gpui_kit::test]
fn a_change_on_the_server_meanwhile_is_a_conflict_with_two_choices(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        window.click("inbound-on", cx);
        retype(window, cx, "inbound-description", "Mine.");
    });
    // Someone else turns the endpoint on with another text.
    let theirs = bunsin_core::inbound::InboundConfig {
        enabled: true,
        description: "Theirs.".into(),
        ..Default::default()
    };
    let update = InboundUpdate {
        inbound: theirs.clone(),
        expected: Expected::Unchecked,
    };
    rt.block_on(rig.engine.set_inbound_settings("kim", update)).unwrap();
    on_screen(cx, window, |window, cx| window.click("save-inbound", cx));
    wait_for_saves(cx, &shell, 1);
    on_screen(cx, window, |window, cx| {
        assert!(label(window, "inbound-conflict").contains("Nothing was saved"));
        // The owner's text stays until the owner chooses.
        assert_eq!(value(window, "inbound-description"), "Mine.");
        window.click("inbound-load", cx);
    });
    on_screen(cx, window, |window, cx| {
        assert!(window.try_find("inbound-conflict").is_none());
        assert_eq!(value(window, "inbound-description"), "Theirs.");
        retype(window, cx, "inbound-description", "Mine after all.");
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 2);
    assert_eq!(
        rt.block_on(rig.engine.inbound_settings("kim")).unwrap().description,
        "Mine after all."
    );
}

#[gpui_kit::test]
fn registries_are_added_refused_by_the_address_rules_removed_and_saved(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        assert_eq!(
            label(window, "registry-count"),
            "Registries: none, so the agent has no search"
        );
        window.click("add-registry", cx);
        assert_eq!(label(window, "registries-message"), "Enter a name and an address.");
        retype(window, cx, "new-registry-name", "corp");
        retype(window, cx, "new-registry-url", "http://127.0.0.1:9/v1");
        // Text in the fields that is not added would be lost, so Save refuses it.
        window.click("save-registries", cx);
        assert_eq!(
            label(window, "registries-message"),
            "Add the registry or clear its fields first"
        );
        window.click("add-registry", cx);
        assert_eq!(label(window, "registry-0"), "corp · http://127.0.0.1:9/v1");
        window.click("save-registries", cx);
    });
    wait_for_saves(cx, &shell, 1);
    on_screen(cx, window, |window, cx| {
        // The server's address rules refuse an address inside its own network.
        assert!(label(window, "registries-result").contains("ARD registry `corp`"));
        assert_eq!(label(window, "registries-changes"), "Not saved");
        window.click("remove-registry-0", cx);
        retype(window, cx, "new-registry-name", "corp");
        retype(window, cx, "new-registry-url", "https://registry.example/v1");
        window.click("add-registry", cx);
        window.click("save-registries", cx);
    });
    wait_for_saves(cx, &shell, 2);
    let stored = rt.block_on(rig.engine.ard_registries("kim")).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].url, "https://registry.example/v1");
    on_screen(cx, window, |window, _| {
        assert_eq!(label(window, "registries-result"), "Saved");
        assert_eq!(label(window, "registry-count"), "Registries: 1");
    });
}

#[gpui_kit::test]
fn a_webhook_is_added_gets_its_secret_masked_and_is_removed_with_it(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let slack = ApiConnectorUpdate {
        api: ApiConfig {
            service: ApiService::Slack,
            base_url: "https://slack.com/api".into(),
            auth: ApiAuthMethod::Bearer,
            email: None,
        },
        token: TokenChange::Set("xoxb-window-test".into()),
        expected: Expected::Unchecked,
    };
    rt.block_on(rig.engine.set_api_connector("kim", "slackapi", slack))
        .unwrap();
    rig.engine.add_outer_listener(OuterListener {
        scope: InboundScope::Public,
        url: "https://hooks.acme.com".into(),
    });
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "webhook-count"), "Webhooks: none");
        // A connector that is not a REST API connector of Slack or Jira is refused on Save.
        retype(window, cx, "new-webhook-name", "other");
        retype(window, cx, "new-webhook-connector", "slack");
        window.click("add-webhook", cx);
        retype(window, cx, "new-webhook-name", "slack-events");
        retype(window, cx, "new-webhook-connector", "slackapi");
        retype(window, cx, "new-webhook-skip", "U-KIM, U-KIM-BOT");
        window.click("new-webhook-public", cx);
        window.click("add-webhook", cx);
        assert_eq!(
            label(window, "webhook-slack-events"),
            "slack-events → slackapi · public · skips U-KIM, U-KIM-BOT"
        );
        assert_eq!(label(window, "webhook-state-slack-events"), "Not saved yet");
        // A secret can be stored only for a webhook that the server has.
        assert!(window.try_find("webhook-secret-slack-events").is_none());
        window.click("save-webhooks", cx);
    });
    wait_for_saves(cx, &shell, 1);
    on_screen(cx, window, |window, cx| {
        assert!(label(window, "webhooks-result").contains("needs a REST API connector of Slack or Jira"));
        window.click("remove-webhook-other", cx);
        window.click("save-webhooks", cx);
    });
    wait_for_saves(cx, &shell, 2);
    let stored = rt.block_on(rig.engine.webhooks("kim")).unwrap();
    assert_eq!(stored.keys().collect::<Vec<_>>(), ["slack-events"]);
    assert_eq!(stored["slack-events"].skip_authors, ["U-KIM", "U-KIM-BOT"]);
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "webhooks-result"), "Saved");
        assert_eq!(
            label(window, "webhook-state-slack-events"),
            "No signing secret: every delivery is refused"
        );
        assert_eq!(
            label(window, "webhook-urls-slack-events"),
            "https://hooks.acme.com/hooks/kim/slack-events"
        );
        window.click("webhook-secret-slack-events", cx);
    });
    on_screen(cx, window, |window, cx| {
        window.click("webhook-secret", cx);
        window.input(SECRET, cx);
        // The secret sits in a masked field that reports no value, and in no label.
        assert_eq!(
            window.find("webhook-secret").role(),
            Some(gpui_kit::Role::PasswordInput)
        );
        assert!(!screen_texts(window).iter().any(|text| text.contains(SECRET)));
        window.click("store-webhook-secret", cx);
    });
    wait_for_saves(cx, &shell, 3);
    on_screen(cx, window, |window, _| {
        assert_eq!(label(window, "webhook-state-slack-events"), "Signing secret stored");
        assert_eq!(label(window, "webhook-secret-result"), "Signing secret stored");
        // The field closed after the store.
        assert!(window.try_find("webhook-secret").is_none());
        assert!(!screen_texts(window).iter().any(|text| text.contains(SECRET)));
    });
    // The window state never holds the secret.
    let state = shell.read_with(cx, |s, _| format!("{:?}", s.state));
    assert!(!state.contains(SECRET));

    // Removed, the webhook takes its secret with it: added back from the settings, it has none.
    on_screen(cx, window, |window, cx| {
        window.click("remove-webhook-slack-events", cx);
        window.click("save-webhooks", cx);
    });
    wait_for_saves(cx, &shell, 4);
    assert!(rt.block_on(rig.engine.webhooks("kim")).unwrap().is_empty());
    let update = bunsin_api::WebhooksUpdate {
        webhooks: stored,
        expected: Expected::Unchecked,
    };
    rt.block_on(rig.engine.set_webhooks("kim", update)).unwrap();
    let status = rt.block_on(rig.engine.inbound_status("kim")).unwrap();
    assert!(!status.webhooks[0].secret_stored);
}

/// Types one skill into the open skill fields and keeps it. The fields must be open.
fn type_skill(window: &mut Window, cx: &mut App, id: &str, name: &str, tags: &str, examples: &str) {
    retype(window, cx, "skill-id", id);
    retype(window, cx, "skill-name", name);
    window.within("skill-description").click("input-state", cx);
    window.press("cmd-a", cx);
    window.input(&format!("{name}. The owner approves it first."), cx);
    retype(window, cx, "skill-tags", tags);
    window.within("skill-examples").click("input-state", cx);
    window.press("cmd-a", cx);
    window.input(examples, cx);
}

#[gpui_kit::test]
fn the_owner_adds_changes_and_removes_skills_and_the_card_keeps_their_order(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        assert_eq!(
            label(window, "skill-count"),
            "Skills of the Agent Card: none, so the card has the built-in skill ask"
        );
        assert!(label(window, "skills-help").contains("every write waits for your approval"));
        assert!(window.try_find("skill-id").is_none());
        window.click("inbound-on", cx);
        retype(window, cx, "inbound-description", "Questions and tickets.");
        window.click("inbound-a2a", cx);
    });
    on_screen(cx, window, |window, cx| window.click("add-skill", cx));
    on_screen(cx, window, |window, cx| {
        // A skill without a tag is not kept, and the fields stay open.
        type_skill(window, cx, "file-ticket", "File a ticket", "", "");
        window.click("keep-skill", cx);
    });
    on_screen(cx, window, |window, cx| {
        assert_eq!(
            label(window, "inbound-message"),
            "Enter an ID, a name, a description and at least one tag."
        );
        // Save is refused while the fields are open, so a skill half typed is never lost.
        window.click("save-inbound", cx);
        assert_eq!(label(window, "inbound-message"), "Keep the skill or cancel it first");
        type_skill(
            window,
            cx,
            "file-ticket",
            "File a ticket",
            " jira,, tickets ",
            "Open a ticket for the login bug\n\nFile the crash report",
        );
        window.click("keep-skill", cx);
    });
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "inbound-message"), "");
        assert_eq!(label(window, "skill-0"), "file-ticket · File a ticket · jira, tickets");
        window.click("add-skill", cx);
    });
    on_screen(cx, window, |window, cx| {
        // An ID that the list has already is not kept.
        type_skill(window, cx, "file-ticket", "Ask", "questions", "");
        window.click("keep-skill", cx);
    });
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "inbound-message"), "A skill with this ID is in the list.");
        retype(window, cx, "skill-id", "ask");
        window.click("keep-skill", cx);
    });
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "skill-count"), "Skills of the Agent Card: 2");
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 1);
    let stored = rt.block_on(rig.engine.inbound_settings("kim")).unwrap();
    let ids: Vec<&str> = stored.skills.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["file-ticket", "ask"]);
    let ticket = &stored.skills[0];
    assert_eq!(ticket.tags, ["jira", "tickets"]);
    assert_eq!(
        ticket.examples,
        ["Open a ticket for the login bug", "File the crash report"]
    );
    assert_eq!(ticket.description, "File a ticket. The owner approves it first.");

    on_screen(cx, window, |window, cx| {
        // The loaded skills read back as the stored ones, so nothing waits to be saved.
        assert_eq!(label(window, "inbound-result"), "Saved");
        assert_eq!(label(window, "inbound-changes"), "");
        window.click("edit-skill-0", cx);
    });
    on_screen(cx, window, |window, cx| {
        // The fields hold the skill. A change keeps its place in the list.
        assert_eq!(value(window, "skill-id"), "file-ticket");
        assert_eq!(value(window, "skill-tags"), "jira, tickets");
        retype(window, cx, "skill-name", "Open a ticket");
        window.click("keep-skill", cx);
    });
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "skill-0"), "file-ticket · Open a ticket · jira, tickets");
        assert_eq!(label(window, "skill-1"), "ask · Ask · questions");
        window.click("remove-skill-1", cx);
    });
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "inbound-changes"), "Not saved");
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 2);
    let stored = rt.block_on(rig.engine.inbound_settings("kim")).unwrap();
    assert_eq!(stored.skills.len(), 1);
    assert_eq!(
        (stored.skills[0].id.as_str(), stored.skills[0].name.as_str()),
        ("file-ticket", "Open a ticket")
    );
}

#[gpui_kit::test]
fn the_server_refuses_a_skill_that_breaks_a_rule_and_the_form_keeps_it(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        window.click("inbound-on", cx);
        retype(window, cx, "inbound-description", "Questions and tickets.");
        window.click("add-skill", cx);
    });
    on_screen(cx, window, |window, cx| {
        // The window keeps the skill; the server checks the ID on save.
        type_skill(window, cx, "file a ticket", "File a ticket", "jira", "");
        window.click("keep-skill", cx);
    });
    on_screen(cx, window, |window, cx| window.click("save-inbound", cx));
    wait_for_saves(cx, &shell, 1);
    on_screen(cx, window, |window, _| {
        let result = label(window, "inbound-result");
        assert!(result.contains("inbound.skills[0].id"), "{result}");
        assert_eq!(label(window, "inbound-changes"), "Not saved");
        assert_eq!(label(window, "skill-0"), "file a ticket · File a ticket · jira");
    });
    assert!(
        rt.block_on(rig.engine.inbound_settings("kim"))
            .unwrap()
            .skills
            .is_empty()
    );
}

#[gpui_kit::test]
fn a_save_that_does_not_touch_the_skills_keeps_them_also_with_a2a_off(cx: &mut TestAppContext) {
    use bunsin_core::inbound::InboundSkill;
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let skill = InboundSkill {
        id: "file-ticket".into(),
        name: "File a ticket".into(),
        description: "Opens a Jira ticket.".into(),
        tags: vec!["jira".into()],
        examples: vec!["Open a ticket for the login bug".into()],
    };
    let inbound = InboundConfig {
        enabled: true,
        description: "Questions about the release calendar.".into(),
        skills: vec![skill],
        ..InboundConfig::default()
    };
    let update = InboundUpdate {
        inbound: inbound.clone(),
        expected: Expected::Unchecked,
    };
    rt.block_on(rig.engine.set_inbound_settings("kim", update)).unwrap();
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        assert_eq!(label(window, "skill-0"), "file-ticket · File a ticket · jira");
        assert_eq!(label(window, "inbound-changes"), "");
        retype(window, cx, "inbound-description", "Questions about releases.");
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 1);
    let stored = rt.block_on(rig.engine.inbound_settings("kim")).unwrap();
    assert_eq!(stored.description, "Questions about releases.");
    assert!(!stored.a2a);
    assert_eq!(stored.skills, inbound.skills);
}

#[gpui_kit::test]
fn the_owner_turns_the_token_check_off_only_for_the_internal_listener(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        // A token is required unless the owner says otherwise.
        assert_eq!(label(window, "inbound-token"), "Caller token: required");
        window.click("inbound-on", cx);
        retype(window, cx, "inbound-description", "Questions about deploys.");
        window.click("inbound-anonymous", cx);
        window.click("inbound-public", cx);
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 1);
    on_screen(cx, window, |window, cx| {
        // The public listener always requires a token, so the server refuses and keeps nothing.
        let result = label(window, "inbound-result");
        assert!(result.contains("inbound.anonymous"), "{result}");
        window.click("inbound-public", cx);
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 2);
    assert!(rt.block_on(rig.engine.inbound_settings("kim")).unwrap().anonymous);
    wait_until(cx, &shell, "the new status", |s| {
        s.state.inbound_status.as_ref().is_some_and(|status| status.anonymous)
    });
    on_screen(cx, window, |window, _| {
        assert_eq!(label(window, "inbound-result"), "Saved");
        assert_eq!(
            label(window, "inbound-token"),
            "Caller token: not required. Anyone who reaches the listener can ask."
        );
    });
}

#[gpui_kit::test]
fn the_owner_writes_agent_card_fields_as_json(cx: &mut TestAppContext) {
    let rt = runtime();
    let rig = rt.block_on(common::rig());
    let (window, shell) = open_agent(cx, &rt, &rig);
    on_screen(cx, window, |window, cx| {
        assert!(label(window, "card-fields-help").contains("The server writes the address"));
        window.click("inbound-on", cx);
        retype(window, cx, "inbound-description", "Questions about deploys.");
        window.within("card-fields").click("input-state", cx);
        window.input("name: Kim", cx);
        window.click("save-inbound", cx);
    });
    on_screen(cx, window, |window, cx| {
        // Text that is no JSON object is not sent.
        assert!(label(window, "inbound-message").starts_with("The Agent Card fields must be one JSON object"));
        window.within("card-fields").click("input-state", cx);
        window.press("cmd-a", cx);
        window.input(
            r#"{"name": "Kim's agent", "documentationUrl": "https://acme.com/kim"}"#,
            cx,
        );
        window.click("save-inbound", cx);
    });
    wait_for_saves(cx, &shell, 1);
    let stored = rt.block_on(rig.engine.inbound_settings("kim")).unwrap();
    let fields = stored.agent_card.unwrap();
    assert_eq!(fields["name"], "Kim's agent");
    assert_eq!(fields["documentationUrl"], "https://acme.com/kim");
    on_screen(cx, window, |window, _| {
        assert_eq!(label(window, "inbound-result"), "Saved");
        // The stored fields load back as the same object, so nothing waits to be saved.
        assert_eq!(label(window, "inbound-changes"), "");
    });
}
