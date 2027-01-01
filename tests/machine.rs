//! Conditions that only fall once the card is seen as a whole.

use serde_json::{Value, json};

fn read(entries: Value) -> Value {
    let card = json!({ "data": { "name": "t", "first_mes": "", "character_book": { "entries": entries } } });
    serde_json::to_value(stt::extract(card.to_string().as_bytes()).unwrap()).unwrap()
}

fn entry(name: &str, order: i64, text: &str) -> Value {
    json!({ "comment": name, "constant": true, "position": 0, "order": order, "content": text })
}

fn state<'v>(found: &'v Value, path: &str) -> &'v Value {
    found["state"].as_array().unwrap().iter().find(|state| state["path"] == path).unwrap()
}

#[test]
fn a_value_worked_out_by_one_entry_reaches_the_conditions_of_the_next() {
    let found = read(json!([
        entry("stage", 1, "<% setvar('stage', getvar('trust') >= 50 ? 'friend' : 'stranger'); %>"),
        entry("friend", 2, "<% if (getvar('stage') === 'friend') { %>She smiles.<% } %>"),
        entry("early", 0, "<% if (getvar('stage') === 'friend') { %>From last turn.<% } %>"),
    ]));
    let when = |text: &str| {
        let id = found["data"].as_array().unwrap().iter().find(|datum| datum["text"] == text).unwrap()["id"].clone();
        found["rules"].as_array().unwrap().iter().find(|rule| rule["do"]["show"] == id).unwrap()["when"].clone()
    };
    assert_eq!(when("She smiles."), json!([">=", ["var", "trust"], 50]));
    assert_eq!(when("From last turn."), json!(["===", ["var", "stage"], "friend"]), "an entry before it still sees the old value");
}

#[test]
fn a_branch_no_reachable_value_opens_is_removed_with_its_text() {
    let open = |extra: &str| {
        read(json!([
            entry("[InitialVariables]", 0, "door: shut"),
            entry("key", 1, "<% if (getvar('door') === 'shut') { setvar('door', 'open'); } %>"),
            entry("a", 2, "<% if (getvar('door') === 'open') { %>Open.<% } %>"),
            entry("b", 3, "<% if (getvar('door') === 'burnt') { %>Ash.<% } %>"),
            entry("c", 4, extra),
        ]))
    };
    let found = open("Rain.");
    assert!(found["data"].as_array().unwrap().iter().all(|datum| datum["text"] != "Ash."));
    assert!(found["eliminated"].as_array().unwrap().iter().any(|gone| gone["text"] == "Ash."));
    // Something not understood might burn the door.
    let found = open("<% while (true) {} %>");
    assert!(found["data"].as_array().unwrap().iter().any(|datum| datum["text"] == "Ash."));
}

#[test]
fn the_phases_of_a_variable_and_the_ways_between_them_come_out() {
    let found = read(json!([
        entry("[InitVar]", 0, "{\"trust\": [0, \"how far she trusts you\"]}"),
        entry("rules", 1, "Change it with <UpdateVariable>."),
        entry("low", 2, "<% if (getvar('stat_data.trust[0]') < 30) { %>Cold.<% } else if (getvar('stat_data.trust[0]') < 60) { %>Warm.<% } else { %>Close.<% } %>"),
        entry("reset", 3, "<% if (getvar('stat_data.trust[0]') >= 60) { setvar('stat_data.trust[0]', 0); } %>"),
    ]));
    let trust = state(&found, "stat_data.trust");
    let phases = trust["phases"].as_array().unwrap();
    assert_eq!(phases.len(), 4, "{phases:#?}");
    assert_eq!(phases[0]["when"], json!(["<", ["var", "stat_data.trust"], 30]));
    assert_eq!(phases[0]["first"], true);
    assert_eq!(phases[2]["when"], json!([">=", ["var", "stat_data.trust"], 60]));
    let moves = trust["moves"].as_array().unwrap();
    assert!(moves.iter().any(|step| step["by"] == "model"));
    assert!(moves.iter().any(|step| step["from"] == json!([2]) && step["to"] == json!([0])), "{moves:#?}");
}

#[test]
fn an_entry_that_mentions_another_s_key_is_named_as_its_source() {
    let key = |name: &str, key: &str, text: &str, more: Value| {
        let mut entry = json!({ "comment": name, "key": [key], "content": text });
        entry.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        entry
    };
    let found = read(json!([
        key("harbour", "harbour", "The lighthouse stands here.", json!({})),
        key("lighthouse", "Lighthouse", "It has been dark for years.", json!({})),
        key("keeper", "lighthouse", "He never left.", json!({ "excludeRecursion": true })),
        key("silent", "silent", "lighthouse", json!({ "preventRecursion": true })),
    ]));
    let sources = |name: &str| found["rules"].as_array().unwrap().iter().find(|rule| rule["name"] == name).unwrap()["when"][2][1]["also_in"].clone();
    assert_eq!(sources("lighthouse"), json!(["/data/character_book/entries/0"]));
    assert_eq!(sources("keeper"), Value::Null);
}

#[test]
fn a_name_one_entry_declares_is_settled_in_the_entries_after_it() {
    let found = read(json!([
        entry("names", 1, "<% const place = getvar('place') || 'harbour'; %>"),
        entry("scene", 2, "<% if (place === 'harbour') { %>Gulls.<% } %>"),
    ]));
    assert_eq!(found["residue"], json!([]));
    let rule = found["rules"].as_array().unwrap().iter().find(|rule| rule["name"] == "scene").unwrap();
    assert!(!rule["when"].to_string().contains("shared"), "{}", rule["when"]);
    let alone = read(json!([entry("scene", 2, "<% if (place === 'harbour') { %>Gulls.<% } %>")]));
    assert_eq!(alone["residue"][0]["reason"], "name nothing in the card declares");
}

#[test]
fn code_a_card_loads_is_read_when_someone_has_it() {
    let card = json!({ "data": { "name": "t", "first_mes": "", "extensions": { "tavern_helper": { "scripts": [
        { "enabled": true, "name": "types", "content": "import 'https://example.com/a/types.js'" }
    ] } } } });
    let bytes = card.to_string();
    let alone = serde_json::to_value(stt::extract(bytes.as_bytes()).unwrap()).unwrap();
    assert_eq!(alone["residue"][0]["reason"], "script loads code from elsewhere");
    let library = |address: &str| match address {
        "https://example.com/a/types.js" => Some("import { trust } from './trust.js'; registerMvuSchema(z.object({ trust: z.number().min(0).max(100).prefault(5) }))".as_bytes().to_vec()),
        "https://example.com/a/trust.js" => Some(b"export const trust = 1;".to_vec()),
        _ => None,
    };
    let found = serde_json::to_value(stt::extract_with(bytes.as_bytes(), &library).unwrap()).unwrap();
    assert_eq!(found["residue"], json!([]));
    let trust = state(&found, "stat_data.trust");
    assert_eq!((&trust["initial"], &trust["shape"]["max"]), (&json!(5), &json!(100.0)));
}

fn page(script: &str) -> Value {
    let card = json!({ "data": { "name": "t", "first_mes": "", "extensions": { "regex_scripts": [
        { "scriptName": "look", "findRegex": "/x/", "replaceString": format!("<body><script>{script}</script></body>"), "markdownOnly": true }
    ] } } });
    serde_json::to_value(stt::extract(card.to_string().as_bytes()).unwrap()).unwrap()
}

#[test]
fn a_page_is_kept_with_all_it_reads_and_does() {
    let found = page(
        "const all = window.parent.TavernHelper.getVariables({ type: 'chat' }); const me = SillyTavern.getContext().name1;
         if (typeof DEBUG !== 'undefined' && typeof Mvu !== 'undefined') Mvu?.getMvuData(); window.mine = new SyntaxError('x');
         document.body.onclick = () => triggerSlash('/send hi'); document.onclick = () => parent.Mvu.replaceMvuData(all); window['setChatMessages']([]);",
    );
    assert_eq!(found["residue"], json!([]));
    let view = &found["rules"][0]["do"]["view"];
    assert_eq!(view["reads"], json!(["Mvu.getMvuData", "SillyTavern.name1", "getVariables"]));
    assert_eq!(view["acts"], json!([{ "call": "Mvu.replaceMvuData" }, { "call": "setChatMessages" }, { "call": "triggerSlash" }, { "call": "triggerSlash", "with": "/send hi" }]));
    assert!(found["ledger"]["pages"].as_u64().unwrap() > 0);
}

#[test]
fn a_page_that_reaches_past_what_it_is_offered_is_left_over() {
    for (script, reason) in [
        ("parent.document.querySelector('#send_but').click()", "reaches into the page around it"),
        ("window.parent.$('#send_textarea').val('x')", "reaches into the page around it"),
        ("parent.somethingElse(1)", "reaches into the page around it"),
        ("const p = window.parent; p.document", "hands on the page around it"),
        ("const p = parent; p.document", "uses parent"),
        ("window[key]()", "reaches into window by a computed name"),
        ("window.top['eval']('1')", "uses eval"),
        ("unknownThing()", "calls unknownThing"),
        ("fetch('/api/x')", "talks to a server"),
    ] {
        let found = page(script);
        let reasons: Vec<_> = found["residue"].as_array().unwrap().iter().map(|one| one["reason"].as_str().unwrap().to_string()).collect();
        assert!(reasons.iter().any(|one| one.contains(reason)), "{script}: {reasons:?}");
    }
}

#[test]
fn nothing_is_concluded_beside_a_page_that_can_write() {
    let card = |script: &str| {
        json!({ "data": { "name": "t", "first_mes": "", "extensions": { "regex_scripts": [
            { "scriptName": "look", "findRegex": "/x/", "replaceString": format!("<body><script>{script}</script></body>"), "markdownOnly": true }
        ] }, "character_book": { "entries": [
            { "id": 1, "keys": [], "constant": true, "enabled": true, "insertion_order": 1, "content": "<% setvar('a', 1) %>", "extensions": {} },
            { "id": 2, "keys": [], "constant": true, "enabled": true, "insertion_order": 2, "content": "<% if (getvar('a') === 2) { %>never<% } %>", "extensions": {} }
        ] } } }).to_string()
    };
    let never = |script: &str| serde_json::to_string(&stt::extract(card(script).as_bytes()).unwrap().rules).unwrap().len();
    assert!(never("getvar('a')") < never("replaceVariables({ a: 2 })"));
}
