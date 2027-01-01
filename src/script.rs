//! Reads the JavaScript a card brings along: what it declares about the
//! state, and whether it can change the story at all.

use crate::files::Library;
use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::Serialize;
use serde_json::Value;

use crate::{expr::Expr, template::{Fail, Scope}};

/// The declared shape of a value.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct Type {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, Type>,
    /// Entries of a list or record, or the choices of a union.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub of: Vec<Type>,
    /// What a written value turns into; `$value` is what was written.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub becomes: Vec<Expr>,
}

#[derive(Debug, Default)]
pub struct Script {
    pub schema: Option<Type>,
    pub reads: BTreeSet<String>,
    /// Host functions it calls that change the story or act for the player.
    pub acts: BTreeSet<Act>,
    /// Why it cannot be judged.
    pub unclear: BTreeSet<String>,
    /// Addresses of code it runs that is not in the card, and whether each
    /// is a page.
    pub loads: BTreeSet<(String, bool)>,
}

/// Something a page or script does to the story.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct Act {
    pub call: String,
    /// What it is first given, when that is written out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
}

const MOST_LOADS: usize = 64;

impl Script {
    /// Judges the code it loads as if it stood in the card.
    pub fn link(mut self, library: Library) -> Self {
        let mut seen = BTreeSet::new();
        let mut queue: Vec<_> = std::mem::take(&mut self.loads).into_iter().collect();
        while let Some((address, as_page)) = queue.pop() {
            if !seen.insert(address.clone()) {
                continue;
            }
            let code = if seen.len() > MOST_LOADS { None } else { library(&address).and_then(|body| String::from_utf8(body).ok()) };
            let Some(code) = code else {
                self.unclear.insert("loads code from elsewhere".into());
                continue;
            };
            let found = if as_page { page(&code) } else { read(&code, true) };
            self.schema = self.schema.or(found.schema);
            self.reads.extend(found.reads);
            self.acts.extend(found.acts);
            self.unclear.extend(found.unclear);
            queue.extend(found.loads.into_iter().map(|(inner, page)| (join(&address, &inner), page)));
        }
        self
    }
}

fn join(base: &str, address: &str) -> String {
    url::Url::parse(base).and_then(|base| base.join(address)).map_or_else(|_| address.to_string(), |whole| whole.to_string())
}

const READS: &[&str] = &[
    "getVariables", "getAllVariables", "getvar", "getChatMessages", "getCurrentMessageId", "getLastMessageId", "getMessageId", "getIframeName",
    "waitGlobalInitialized", "eventOn", "eventOnce", "eventMakeFirst", "eventMakeLast", "eventRemoveListener", "eventClearAll", "eventClearEvent",
    "eventClearListener", "getButtonEvent", "getScriptId", "getScriptName", "getScriptButtons", "getScriptInfo", "getWorldbook", "getWorldbookNames",
    "getLorebookEntries", "getLorebooks", "getCharWorldbookNames", "getChatWorldbookName", "getGlobalWorldbookNames", "getCurrentCharPrimaryLorebook",
    "getCharLorebooks", "getCharAvatarPath", "getCharData", "getCharacter", "getCurrentCharacterName", "getCurrentCharacterId", "getPreset",
    "getLoadedPresetName", "getPresetNames", "getTavernRegexes", "getTavernHelperVersion", "getTavernVersion", "getModelList", "substitudeMacros",
    "formatAsDisplayedMessage", "formatAsTavernRegexedString", "retrieveDisplayedMessage", "errorCatched", "getAudioSettings", "getAudioList",
    "tavern_events", "iframe_events", "reloadIframe", "playAudio", "pauseAudio", "setAudioSettings", "appendAudioList", "replaceAudioList",
    "Mvu.getMvuData", "Mvu.events", "Mvu.getMvuVariable", "Mvu.isDuringExtraAnalysis", "registerMvuSchema", "registerVariableSchema",
];

/// Globals that reach no further than the page they run in.
const PLAIN: &[&str] = &[
    "Math", "JSON", "Object", "Array", "String", "Number", "Boolean", "Date", "Map", "Set", "WeakMap", "WeakSet", "Symbol", "Promise", "RegExp", "Error",
    "TypeError", "RangeError", "BigInt", "Intl", "Reflect", "Proxy", "parseInt", "parseFloat", "isNaN", "isFinite", "NaN", "Infinity", "undefined", "encodeURIComponent",
    "decodeURIComponent", "encodeURI", "decodeURI", "escape", "unescape", "console", "document", "navigator", "performance", "setTimeout", "clearTimeout",
    "setInterval", "clearInterval", "requestAnimationFrame", "cancelAnimationFrame", "requestIdleCallback", "queueMicrotask", "structuredClone", "alert", "confirm", "prompt",
    "getComputedStyle", "matchMedia", "localStorage", "sessionStorage", "indexedDB", "Event", "CustomEvent", "KeyboardEvent", "MouseEvent", "PointerEvent", "Node", "NodeFilter", "Element",
    "HTMLElement", "HTMLInputElement", "HTMLImageElement", "HTMLTextAreaElement", "Image", "Audio", "AudioContext", "FileReader", "File", "Blob", "FormData", "URL", "URLSearchParams", "DOMParser",
    "TextEncoder", "TextDecoder", "AbortController", "MutationObserver", "ResizeObserver", "IntersectionObserver", "CSS", "Path2D", "Uint8Array", "Uint8ClampedArray", "Uint16Array", "Uint32Array", "Int32Array", "Float32Array", "Float64Array",
    "ArrayBuffer", "DataView", "crypto", "btoa", "atob", "screen", "innerWidth", "innerHeight", "scrollTo", "addEventListener", "removeEventListener", "dispatchEvent", "devicePixelRatio", "visualViewport", "event",
    "window", "self", "globalThis", "this", "arguments", "$", "jQuery", "_", "z", "toastr", "YAML", "Vue", "VueRouter", "Pinia", "gsap", "echarts", "Chart", "marked", "showdown", "dayjs", "moment", "tailwind", "lucide", "Swal", "d3", "exports", "module",
    "SyntaxError", "ReferenceError", "EvalError", "URIError", "AggregateError", "SuppressedError", "DOMException", "WeakRef", "FinalizationRegistry", "Iterator", "Atomics", "SharedArrayBuffer",
    "Int8Array", "Int16Array", "BigInt64Array", "BigUint64Array", "Float16Array", "AsyncDisposableStack", "DisposableStack",
    "HTMLDivElement", "HTMLSpanElement", "HTMLButtonElement", "HTMLSelectElement", "HTMLCanvasElement", "HTMLVideoElement", "HTMLAudioElement", "HTMLMediaElement", "HTMLAnchorElement", "HTMLFormElement", "HTMLLabelElement",
    "HTMLStyleElement", "HTMLLinkElement", "HTMLScriptElement", "HTMLTemplateElement", "HTMLDetailsElement", "HTMLDialogElement", "HTMLOptionElement", "HTMLBodyElement", "HTMLSlotElement", "HTMLCollection", "NodeList",
    "SVGElement", "SVGSVGElement", "MathMLElement", "Document", "DocumentFragment", "ShadowRoot", "Text", "Comment", "CharacterData", "Attr", "Range", "Selection", "DOMRect", "DOMMatrix", "DOMPoint", "DOMTokenList", "EventTarget",
    "UIEvent", "FocusEvent", "InputEvent", "TouchEvent", "Touch", "WheelEvent", "DragEvent", "ClipboardEvent", "AnimationEvent", "TransitionEvent", "MessageEvent", "ErrorEvent", "ProgressEvent", "StorageEvent", "PromiseRejectionEvent", "CompositionEvent",
    "Storage", "StyleSheet", "CSSStyleSheet", "CSSRule", "CSSStyleRule", "CSSImportRule", "CSSFontFaceRule", "CSSMediaRule", "CSSKeyframesRule", "FontFace", "customElements", "CustomElementRegistry", "ImageData", "ImageBitmap", "createImageBitmap", "OffscreenCanvas",
    "CanvasRenderingContext2D", "WebGLRenderingContext", "WebGL2RenderingContext", "AbortSignal", "Headers", "Request", "Response", "ReadableStream", "WritableStream", "TransformStream", "CompressionStream", "DecompressionStream", "FileList", "MediaQueryList",
    "MutationRecord", "PerformanceObserver", "ResizeObserverEntry", "IDBKeyRange", "IDBRequest", "scrollX", "scrollY", "scroll", "scrollBy", "pageXOffset", "pageYOffset", "outerWidth", "outerHeight", "getSelection", "cancelIdleCallback", "reportError", "isSecureContext",
    "origin", "name", "WorkerGlobalScope", "process", "global", "define", "require", "DOMPurify", "hljs", "React", "ReactDOM", "anime", "THREE", "PIXI", "Sortable", "html2canvas", "Typed", "confetti", "pako", "JSZip", "LZString", "jsyaml", "JSON5", "Zod",
];

/// What the site around a page offers through `SillyTavern`, without being
/// changed by it.
const LOOKS: &[&str] = &[
    "chat", "name1", "name2", "characters", "characterId", "chatId", "groups", "groupId", "chatMetadata", "extensionSettings", "getCurrentChatId", "getRequestHeaders", "eventTypes", "event_types", "tokenizers", "getTokenCountAsync",
    "getTokenCount", "substituteParams", "substituteParamsExtended", "getCharacterCardFields", "getThumbnailUrl", "onlineStatus", "maxContext", "mainApi", "chatCompletionSettings", "textCompletionSettings", "powerUserSettings", "isMobile", "shouldSendOnEnter", "t", "translate",
    "getCurrentLocale", "uuidv4", "humanizedDateTime", "timestampToMoment", "loadWorldInfo", "getWorldInfoPrompt", "getPresetManager", "POPUP_TYPE", "POPUP_RESULT", "Popup", "callGenericPopup", "callPopup", "showLoader", "hideLoader", "messageFormatting", "libs", "symbols", "constants",
];

/// Members of `window` that lead out of the page.
const DOORS: &[&str] = &["parent", "top", "opener", "frames", "eval", "Function", "SillyTavern", "TavernHelper", "Mvu", "EjsTemplate", "fetch", "location"];

/// Libraries fetched by address whose code is known, by a part of it.
const KNOWN: &[&str] = &[
    "/StageDog/tavern_resource/dist/util/mvu_zod.js", "/npm/pinia", "/npm/vue", "/npm/jquery", "/npm/lodash", "/npm/compare-versions", "/npm/zod", "/npm/yaml", "/npm/gsap", "/npm/echarts",
    "/npm/chart.js", "/npm/marked", "/npm/dayjs", "/npm/klona", "/npm/@fortawesome", "/npm/dedent", "/ajax/libs/", "cdn.tailwindcss.com", "code.jquery.com", "/npm/tailwindcss", "/npm/@tailwindcss", "/npm/lucide", "unpkg.com/vue",
    "unpkg.com/lucide", "/MagicalAstrogy/MagVarUpdate",
];

/// `module`: the code may import.
pub fn read(code: &str, module: bool) -> Script {
    let mut found = Script::default();
    let memory = Allocator::default();
    let kind = if module { SourceType::mjs() } else { SourceType::cjs() };
    let parsed = Parser::new(&memory, code, kind).parse();
    if !parsed.diagnostics.is_empty() {
        found.unclear.insert("script is not valid JavaScript".into());
        return found;
    }
    let mut names = Names::default();
    names.visit_program(&parsed.program);
    let mut walk = Reach { found: &mut found, own: names.0 };
    walk.visit_program(&parsed.program);
    if found.reads.contains("registerMvuSchema") {
        match schema(&parsed.program, code) {
            Ok(schema) => found.schema = Some(schema),
            Err(reason) => drop(found.unclear.insert(format!("schema: {reason}"))),
        }
    }
    found
}

/// A page: its scripts, the handlers in its tags, and what it loads.
pub fn page(html: &str) -> Script {
    let mut all = Script::default();
    let mut add = |script: Script| {
        all.reads.extend(script.reads);
        all.acts.extend(script.acts);
        all.unclear.extend(script.unclear);
        all.loads.extend(script.loads);
    };
    let regex = |pattern: &str| regex::Regex::new(pattern).expect("the pattern is fixed");
    let html = regex(r"(?s)<!--.*?-->").replace_all(html, "");
    for block in regex(r"(?is)<script\b([^>]*)>(.*?)</script\s*>").captures_iter(&html) {
        let head = &block[1];
        if let Some(from) = regex(r#"(?i)\bsrc\s*=\s*["']?([^"'\s>]+)"#).captures(head) {
            if !known(&from[1]) {
                add(Script { loads: [(from[1].to_string(), false)].into(), ..Script::default() });
            }
            continue;
        }
        if regex(r#"(?i)type\s*=\s*["']?(application/(ld\+)?json|text/(template|html|x-|plain))"#).is_match(head) {
            continue;
        }
        add(read(&block[2], head.to_lowercase().contains("module")));
    }
    if regex(r"(?i)<script\b").find_iter(&html).count() > regex(r"(?is)<script\b[^>]*>.*?</script\s*>").find_iter(&html).count() {
        add(Script { unclear: ["script that never closes".to_string()].into(), ..Script::default() });
    }
    let bare = regex(r"(?is)<script\b[^>]*>.*?</script\s*>").replace_all(&html, "");
    for tag in regex(r#"(?s)<[a-zA-Z][^<>]*(?:"[^"]*"|'[^']*'|[^<>"'])*>"#).find_iter(&bare) {
        for handler in regex(r#"(?is)\son\w+\s*=\s*(?:"([^"]*)"|'([^']*)')"#).captures_iter(tag.as_str()) {
            let code = handler.get(1).or(handler.get(2)).map_or("", |code| code.as_str()).replace("&quot;", "\"").replace("&#39;", "'").replace("&amp;", "&");
            let mut inside = read(&format!("(function(){{{code}\n}})"), false);
            // Functions its own scripts declare were judged with them.
            inside.unclear.retain(|reason| !reason.starts_with("calls ") || !html.contains(&format!("function {}", &reason[6..])) && !html.contains(&format!("{} =", &reason[6..])) && !html.contains(&format!("{}=", &reason[6..])));
            add(inside);
        }
        if regex(r"(?i)javascript:|<iframe\b|<object\b|<embed\b").is_match(tag.as_str()) {
            add(Script { unclear: ["opens another page".to_string()].into(), ..Script::default() });
        }
    }
    all
}

fn known(address: &str) -> bool {
    KNOWN.iter().any(|part| address.contains(part)) && (address.starts_with("https://") || address.starts_with("//") || address.starts_with("http://cdn"))
}

/// Every name the code itself introduces.
#[derive(Default)]
struct Names(BTreeSet<String>);

impl<'a> Visit<'a> for Names {
    fn visit_binding_identifier(&mut self, name: &BindingIdentifier<'a>) {
        self.0.insert(name.name.to_string());
    }
}

/// The names from a global down to what is used of it: `window.a?.b.c` is
/// `a`, `b`, `c`. Around a page is the same site it was written for, so what
/// `parent` and `top` hold is what the page is given itself.
struct Path {
    names: Vec<String>,
    /// Reached through the page around this one.
    outside: bool,
}

fn path_of(expression: &Expression, own: &BTreeSet<String>) -> Option<Path> {
    let mut names = Vec::new();
    let mut at = expression;
    loop {
        at = match at {
            Expression::Identifier(name) if !own.contains(name.name.as_str()) => {
                names.push(name.name.to_string());
                break;
            }
            Expression::StaticMemberExpression(member) => {
                names.push(member.property.name.to_string());
                &member.object
            }
            Expression::ComputedMemberExpression(member) => match &member.expression {
                Expression::StringLiteral(key) => {
                    names.push(key.value.as_str()?.to_string());
                    &member.object
                }
                _ => return None,
            },
            // `SillyTavern.getContext()` is what `SillyTavern` offers.
            Expression::CallExpression(call) if call.arguments.is_empty() => match &call.callee {
                Expression::StaticMemberExpression(member) if member.property.name == "getContext" => &member.object,
                _ => return None,
            },
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::StaticMemberExpression(member) => {
                    names.push(member.property.name.to_string());
                    &member.object
                }
                _ => return None,
            },
            Expression::ParenthesizedExpression(inner) => &inner.expression,
            _ => return None,
        };
    }
    names.reverse();
    let lead = names.iter().take_while(|name| matches!(name.as_str(), "window" | "self" | "globalThis" | "parent" | "top")).count();
    let outside = names[..lead].iter().any(|name| matches!(name.as_str(), "parent" | "top"));
    Some(Path { names: names.split_off(lead), outside })
}

struct Reach<'f> {
    found: &'f mut Script,
    own: BTreeSet<String>,
}

impl Reach<'_> {
    fn load(&mut self, address: &str, page: bool) {
        if !known(address) {
            self.found.loads.insert((address.to_string(), page));
        }
    }

    fn act(&mut self, name: &str) {
        self.found.acts.insert(Act { call: name.into(), with: None });
    }

    /// Judges a use of something global. False when it says nothing by
    /// itself and its parts have to be looked at.
    fn path(&mut self, path: &Path) -> bool {
        let names: Vec<&str> = path.names.iter().map(String::as_str).collect();
        match names.as_slice() {
            [] => false,
            ["TavernHelper", name, ..] => {
                self.name(name);
                true
            }
            ["Mvu", key, ..] => {
                let name = format!("Mvu.{key}");
                if READS.contains(&name.as_str()) {
                    self.found.reads.insert(name);
                } else {
                    self.act(&name);
                }
                true
            }
            ["SillyTavern", "getContext"] => true,
            ["SillyTavern", name, ..] => {
                let whole = format!("SillyTavern.{name}");
                if LOOKS.contains(name) {
                    self.found.reads.insert(whole);
                } else {
                    self.act(&whole);
                }
                true
            }
            // The host's own page: its boxes, buttons and styles.
            ["document" | "$" | "jQuery", ..] if path.outside => {
                self.found.unclear.insert("reaches into the page around it".into());
                true
            }
            [name, ..] if path.outside || path.names.len() > 1 || DOORS.contains(name) || HOST.contains(name) || READS.contains(name) => {
                let known = DOORS.contains(name) || HOST.contains(name) || READS.contains(name);
                if known {
                    self.name(name);
                } else if path.outside && !PLAIN.contains(name) {
                    self.found.unclear.insert("reaches into the page around it".into());
                } else if !path.outside {
                    return false;
                }
                true
            }
            _ => false,
        }
    }

    fn name(&mut self, name: &str) {
        if READS.contains(&name) {
            self.found.reads.insert(name.into());
        } else if HOST.contains(&name) {
            self.act(name);
        } else if matches!(name, "eval" | "Function" | "Worker" | "SharedWorker" | "importScripts" | "postMessage" | "parent" | "top" | "opener") {
            self.found.unclear.insert(format!("uses {name}"));
        } else if matches!(name, "fetch" | "XMLHttpRequest" | "WebSocket" | "EventSource") {
            self.found.unclear.insert("talks to a server".into());
        } else if matches!(name, "SillyTavern" | "TavernHelper" | "EjsTemplate" | "location" | "open" | "history") {
            self.found.unclear.insert(format!("uses {name}"));
        } else if !PLAIN.contains(&name) && !name.trim_start_matches('$').chars().all(|c| c.is_ascii_digit()) {
            self.found.unclear.insert(format!("calls {name}"));
        }
    }
}

const HOST: &[&str] = &[
    "replaceVariables", "updateVariablesWith", "insertOrAssignVariables", "insertVariables", "deleteVariable", "triggerSlash", "triggerSlashWithResult", "setChatMessages",
    "setChatMessage", "createChatMessages", "deleteChatMessages", "rotateChatMessages", "refreshOneMessage", "generate", "generateRaw", "stopAllGeneration", "stopGenerationById", "injectPrompts",
    "uninjectPrompts", "eventEmit", "eventEmitAndWait", "eventOnButton", "replaceWorldbook", "updateWorldbookWith", "createWorldbook", "createOrReplaceWorldbook", "deleteWorldbook", "createWorldbookEntries",
    "deleteWorldbookEntries", "rebindCharWorldbooks", "rebindChatWorldbook", "rebindGlobalWorldbooks", "getOrCreateChatWorldbook", "getOrCreateChatLorebook", "setLorebookEntries", "createLorebookEntries",
    "deleteLorebookEntries", "updateLorebookEntriesWith", "replaceLorebookEntries", "createLorebook", "deleteLorebook", "setLorebookSettings", "setCurrentCharLorebooks", "setChatLorebook", "replaceTavernRegexes",
    "updateTavernRegexesWith", "replaceCharacter", "updateCharacterWith", "createCharacter", "createOrReplaceCharacter", "deleteCharacter", "replacePreset", "updatePresetWith", "setPreset", "loadPreset", "createPreset", "importRawCharacter", "importRawWorldbook",
    "importRawChat", "importRawPreset", "importRawTavernRegex", "replaceScriptButtons", "updateScriptButtonsWith", "appendInexistentScriptButtons", "replaceScriptInfo", "initializeGlobal", "registerMacroLike", "unregisterMacroLike",
    "installExtension", "updateExtension", "uninstallExtension", "reinstallExtension", "builtin", "setvar", "getContext", "executeSlashCommands", "executeSlashCommandsWithOptions",
];

impl<'a> Visit<'a> for Reach<'_> {
    fn visit_identifier_reference(&mut self, name: &IdentifierReference<'a>) {
        let name = name.name.as_str();
        if name == "Mvu" {
            // Judged by its member below; bare, it is handed to someone.
            self.found.unclear.insert("hands on Mvu".into());
        } else if !self.own.contains(name) || READS.contains(&name) || HOST.contains(&name) {
            self.name(name);
        }
    }

    fn visit_member_expression(&mut self, member: &MemberExpression<'a>) {
        let whole = match member {
            MemberExpression::StaticMemberExpression(inner) => path_of(&inner.object, &self.own).map(|mut path| {
                let last = inner.property.name.as_str();
                // `window.parent` itself names nothing yet.
                if path.names.is_empty() && matches!(last, "parent" | "top" | "window" | "self") {
                    path.outside |= matches!(last, "parent" | "top");
                } else {
                    path.names.push(last.into());
                }
                path
            }),
            MemberExpression::ComputedMemberExpression(inner) => {
                self.visit_expression(&inner.expression);
                match (path_of(&inner.object, &self.own), &inner.expression) {
                    (Some(mut path), Expression::StringLiteral(key)) => {
                        path.names.push(key.value.as_str().unwrap_or_default().into());
                        Some(path)
                    }
                    (Some(path), _) if path.names.is_empty() => {
                        self.found.unclear.insert("reaches into window by a computed name".into());
                        return;
                    }
                    _ => return self.visit_expression(&inner.object),
                }
            }
            MemberExpression::PrivateFieldExpression(_) => None,
        };
        if let Some(path) = whole {
            if path.names.is_empty() {
                self.found.unclear.insert("hands on the page around it".into());
                return;
            }
            // A plain member of `window` is the page's own.
            let bare = matches!(member.object(), Expression::Identifier(name) if matches!(name.name.as_str(), "window" | "self" | "globalThis"));
            if self.path(&path) || bare {
                return;
            }
        }
        walk::walk_member_expression(self, member);
    }

    // Asking whether something is there does not use it.
    fn visit_unary_expression(&mut self, unary: &UnaryExpression<'a>) {
        if unary.operator != oxc_syntax::operator::UnaryOperator::Typeof {
            walk::walk_unary_expression(self, unary);
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(path) = path_of(&call.callee, &self.own)
            && let Some(name) = path.names.last()
            && (HOST.contains(&name.as_str()) || path.names.len() == 2 && matches!(path.names[0].as_str(), "Mvu" | "SillyTavern"))
        {
            let first = match call.arguments.first().and_then(Argument::as_expression) {
                Some(Expression::StringLiteral(text)) => text.value.as_str().map(str::to_string),
                Some(Expression::TemplateLiteral(text)) if text.expressions.is_empty() => text.quasis.first().and_then(|part| part.value.cooked.as_ref()).and_then(|text| text.as_str()).map(str::to_string),
                _ => None,
            };
            let call = if path.names.len() == 2 && path.names[0] != "TavernHelper" { path.names.join(".") } else { name.clone() };
            if let Some(with) = first
                && !READS.contains(&call.as_str())
            {
                self.found.acts.insert(Act { call, with: Some(with) });
            }
        }
        if let Expression::StaticMemberExpression(member) = &call.callee {
            let method = member.property.name.as_str();
            // jQuery's `load` and `getScript` run what they fetch, and a
            // function's `constructor` makes a new one from text.
            if method == "load" && let Some(Expression::StringLiteral(address)) = call.arguments.first().and_then(Argument::as_expression) {
                self.load(address.value.as_str().unwrap_or_default(), true);
            } else if method == "load" && !call.arguments.is_empty() && matches!(call.arguments[0].as_expression(), Some(Expression::StringLiteral(_) | Expression::TemplateLiteral(_) | Expression::BinaryExpression(_)))
                || matches!(method, "getScript" | "ajax" | "constructor")
            {
                self.found.unclear.insert("loads code from elsewhere".into());
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_import_declaration(&mut self, import: &ImportDeclaration<'a>) {
        self.load(import.source.value.as_str().unwrap_or_default(), false);
    }

    fn visit_export_all_declaration(&mut self, export: &ExportAllDeclaration<'a>) {
        self.load(export.source.value.as_str().unwrap_or_default(), false);
    }

    fn visit_import_expression(&mut self, import: &ImportExpression<'a>) {
        match &import.source {
            Expression::StringLiteral(address) => self.load(address.value.as_str().unwrap_or_default(), false),
            _ => drop(self.found.unclear.insert("loads code from an address made in play".into())),
        }
    }

    fn visit_string_literal(&mut self, text: &StringLiteral<'a>) {
        if text.value.as_str().unwrap_or_default().to_lowercase().contains("<script") {
            self.found.unclear.insert("writes a script into the page".into());
        }
    }

    fn visit_template_element(&mut self, text: &TemplateElement<'a>) {
        if text.value.raw.as_str().to_lowercase().contains("<script") {
            self.found.unclear.insert("writes a script into the page".into());
        }
    }
}

/// The type given to `registerMvuSchema`.
fn schema(program: &Program, code: &str) -> Fail<Type> {
    struct Find<'s> {
        names: BTreeMap<String, (u32, u32)>,
        given: Option<(u32, u32)>,
        scope: &'s mut Scope,
        code: &'s str,
    }
    impl<'a> Visit<'a> for Find<'_> {
        fn visit_variable_declarator(&mut self, item: &VariableDeclarator<'a>) {
            if let (BindingPattern::BindingIdentifier(name), Some(value)) = (&item.id, &item.init) {
                let span = oxc_span::GetSpan::span(value);
                self.names.insert(name.name.to_string(), (span.start, span.end));
                self.scope.define(name.name.as_str(), value, self.code);
            }
            walk::walk_variable_declarator(self, item);
        }

        fn visit_function(&mut self, function: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
            self.scope.define_function(function, self.code);
            walk::walk_function(self, function, flags);
        }

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if matches!(&call.callee, Expression::Identifier(name) if name.name == "registerMvuSchema")
                && let Some(given) = call.arguments.first().and_then(Argument::as_expression)
            {
                let span = oxc_span::GetSpan::span(given);
                self.given = Some((span.start, span.end));
            }
            walk::walk_call_expression(self, call);
        }
    }
    let mut scope = Scope::default();
    let mut find = Find { names: BTreeMap::new(), given: None, scope: &mut scope, code };
    find.visit_program(program);
    let (names, given) = (find.names, find.given.ok_or("nothing is registered")?);
    Types { names, scope, code }.at(given, 0)
}

struct Types<'s> {
    names: BTreeMap<String, (u32, u32)>,
    scope: Scope,
    code: &'s str,
}

impl Types<'_> {
    fn at(&self, (start, end): (u32, u32), depth: usize) -> Fail<Type> {
        if depth > 32 {
            return Err("a type inside itself".into());
        }
        let memory = Allocator::default();
        let source = format!("({}\n)", &self.code[start as usize..end as usize]);
        let parsed = Parser::new(&memory, &source, SourceType::mjs()).parse();
        match parsed.program.body.first() {
            Some(Statement::ExpressionStatement(line)) if parsed.diagnostics.is_empty() => self.of(&line.expression, &source, depth),
            _ => Err("a type that cannot be read".into()),
        }
    }

    fn of(&self, expression: &Expression, source: &str, depth: usize) -> Fail<Type> {
        let call = match expression {
            Expression::ParenthesizedExpression(inner) => return self.of(&inner.expression, source, depth),
            Expression::Identifier(name) => {
                let span = self.names.get(name.name.as_str()).ok_or_else(|| format!("unknown type {}", name.name))?;
                return self.at(*span, depth + 1);
            }
            Expression::ArrowFunctionExpression(lazy) => match lazy.body.as_expression() {
                Some(made) => return self.of(made, source, depth),
                None => return Err("a type made by a function".into()),
            },
            Expression::CallExpression(call) => call,
            _ => return Err("a type in an unknown form".into()),
        };
        let Expression::StaticMemberExpression(member) = &call.callee else { return Err("a type made by a function".into()) };
        let method = member.property.name.as_str();
        let argument = |at: usize| call.arguments.get(at).and_then(Argument::as_expression);
        let constant = |at: usize| -> Fail<Value> {
            match self.scope.value(argument(at).ok_or("a setting without a value")?, source)?.constant() {
                Some(Some(value)) => Ok(value),
                _ => Err("a setting only known during play".into()),
            }
        };
        let root = |object: &Expression| {
            matches!(object, Expression::Identifier(name) if name.name == "z")
                || matches!(object, Expression::StaticMemberExpression(inner) if inner.property.name == "coerce" && matches!(&inner.object, Expression::Identifier(name) if name.name == "z"))
        };
        if root(&member.object) {
            let mut made = Type { kind: method.into(), ..Type::default() };
            let mut each = |list: &Expression| -> Fail<()> {
                let Expression::ArrayExpression(list) = list else { return Err("choices in an unknown form".into()) };
                for item in &list.elements {
                    made.of.push(self.of(item.as_expression().ok_or("spread")?, source, depth)?);
                }
                Ok(())
            };
            match method {
                "string" | "number" | "boolean" | "null" | "undefined" | "any" | "unknown" | "date" | "nan" | "int" | "never" => {}
                "literal" => made.values = vec![constant(0)?],
                "enum" => {
                    made.values = match constant(0)? {
                        Value::Array(values) => values,
                        Value::Object(map) => map.into_iter().map(|(_, value)| value).collect(),
                        _ => return Err("choices in an unknown form".into()),
                    }
                }
                "object" | "strictObject" | "looseObject" => {
                    made.kind = "object".into();
                    made.fields = match argument(0) {
                        Some(fields) => self.fields(fields, source, depth)?,
                        None => BTreeMap::new(),
                    };
                }
                "array" | "set" | "promise" | "lazy" => {
                    let inner = self.of(argument(0).ok_or("a list of nothing")?, source, depth)?;
                    if method == "lazy" {
                        return Ok(inner);
                    }
                    made.of.push(inner);
                }
                "record" | "partialRecord" | "map" => {
                    made.kind = "record".into();
                    for at in 0..call.arguments.len().min(2) {
                        made.of.push(self.of(argument(at).ok_or("spread")?, source, depth)?);
                    }
                }
                "union" | "tuple" => each(argument(0).ok_or("no choices")?)?,
                "discriminatedUnion" => {
                    made.kind = "union".into();
                    each(argument(1).ok_or("no choices")?)?;
                }
                "intersection" => {
                    made = self.of(argument(0).ok_or("no parts")?, source, depth)?;
                    made.fields.extend(self.of(argument(1).ok_or("no parts")?, source, depth)?.fields);
                }
                "preprocess" => {
                    let before = self.scope.apply(argument(0).ok_or("no function")?, source, "$value")?;
                    made = self.of(argument(1).ok_or("no type")?, source, depth)?;
                    made.becomes.insert(0, before);
                }
                other => return Err(format!("z.{other}")),
            }
            return Ok(made);
        }
        let mut made = self.of(&member.object, source, depth)?;
        let number = |value: Value| value.as_f64().ok_or_else(|| "a limit that is not a number".to_string());
        match method {
            "min" | "gte" | "gt" => made.min = Some(number(constant(0)?)?),
            "max" | "lte" | "lt" => made.max = Some(number(constant(0)?)?),
            "length" => {
                let n = number(constant(0)?)?;
                (made.min, made.max) = (Some(n), Some(n));
            }
            "nonnegative" | "positive" => made.min = Some(0.0),
            "nonpositive" | "negative" => made.max = Some(0.0),
            "nonempty" => made.min = Some(1.0),
            "int" => made.kind = "integer".into(),
            "default" | "prefault" | "catch" => {
                // A default may be made by a function; the first word wins,
                // since later ones only apply to what is still missing.
                let given = argument(0).ok_or("a setting without a value")?;
                let value = match given {
                    Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_) => self.scope.apply(given, source, "$value")?,
                    given => self.scope.value(given, source)?,
                };
                match value.constant() {
                    Some(Some(value)) => made.default = made.default.or(Some(value)),
                    _ => return Err("a default only known during play".into()),
                }
            }
            "optional" | "nullish" | "nullable" => made.optional = true,
            "describe" => made.note = constant(0)?.as_str().map(str::to_string),
            "meta" | "brand" | "readonly" | "passthrough" | "strict" | "loose" | "strip" | "required" | "nonoptional" => {}
            "partial" => made.fields.values_mut().for_each(|field| field.optional = true),
            "trim" | "toLowerCase" | "toUpperCase" => {
                let name = match method { "trim" => "trim", "toLowerCase" => "lower", _ => "upper" };
                made.becomes.push(Expr::Op(name, vec![Expr::Var("$value".into())]));
            }
            "regex" => match argument(0) {
                Some(Expression::RegExpLiteral(pattern)) => made.pattern = Some(pattern.regex.pattern.text.to_string()),
                _ => return Err("a pattern only known during play".into()),
            },
            "or" => {
                let other = self.of(argument(0).ok_or("no other choice")?, source, depth)?;
                made = Type { kind: "union".into(), of: vec![made, other], ..Type::default() };
            }
            "and" | "merge" => made.fields.extend(self.of(argument(0).ok_or("no other part")?, source, depth)?.fields),
            "extend" | "safeExtend" => made.fields.extend(self.fields(argument(0).ok_or("no fields")?, source, depth)?),
            "catchall" => made.of = vec![self.of(argument(0).ok_or("no type")?, source, depth)?],
            "rest" => made.of.push(self.of(argument(0).ok_or("no type")?, source, depth)?),
            "transform" | "overwrite" => made.becomes.push(self.scope.apply(argument(0).ok_or("no function")?, source, "$value")?),
            "pipe" => {
                let then = self.of(argument(0).ok_or("no type")?, source, depth)?;
                (made.min, made.max) = (then.min.or(made.min), then.max.or(made.max));
                made.becomes.extend(then.becomes);
            }
            other => return Err(format!(".{other}()")),
        }
        Ok(made)
    }

    fn fields(&self, object: &Expression, source: &str, depth: usize) -> Fail<BTreeMap<String, Type>> {
        let Expression::ObjectExpression(object) = object else { return Err("fields in an unknown form".into()) };
        let mut fields = BTreeMap::new();
        for item in &object.properties {
            match item {
                ObjectPropertyKind::ObjectProperty(item) if !item.method && item.kind == PropertyKind::Init => {
                    let key = item.key.static_name().ok_or("a computed field")?;
                    let key = key.as_str().ok_or("a computed field")?.to_string();
                    let made = self.of(&item.value, source, depth).map_err(|reason| if reason.contains(" in ") { reason } else { format!("{reason} in {key}") })?;
                    fields.insert(key, made);
                }
                ObjectPropertyKind::ObjectProperty(_) => return Err("fields in an unknown form".into()),
                // `...Other.shape`
                ObjectPropertyKind::SpreadProperty(other) => {
                    let inner = match &other.argument {
                        Expression::StaticMemberExpression(member) if member.property.name == "shape" => &member.object,
                        _ => return Err("spread".into()),
                    };
                    fields.extend(self.of(inner, source, depth)?.fields);
                }
            }
        }
        Ok(fields)
    }
}
