// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The embedded browser pane: a second native webview inside the main
//! window that shows the web application under test.
//!
//! The pane is not part of the IDE's interface. It displays other people's
//! pages, and those pages get no access to Quark: the pane's webview has no
//! capability, and it refuses to load the IDE's own origin.
//!
//! To let the assistant look at a page and operate it, the backend
//! evaluates the small scripts below **inside that page**. They are the one
//! exception to the rule that Quark contains no JavaScript; they never run
//! in the IDE's own webview and are kept as small as the job allows.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    browser::{BrowserBounds, BrowserState, ConsoleEntry},
    events,
};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager};

/// The label of the pane's webview.
const LABEL: &str = "browser";
const BLANK: &str = "about:blank";
/// What the pane shows before an address is entered: a page in the
/// system's colours that says what to do. It has no scripts.
const START_PAGE: &str = "data:text/html;charset=utf-8,%3C!doctype%20html%3E%3Cmeta%20name%3D%22color-scheme%22%20content%3D%22light%20dark%22%3E%3Ctitle%3ENew%20page%3C%2Ftitle%3E%3Cbody%20style%3D%22margin%3A0%3Bheight%3A100vh%3Bdisplay%3Agrid%3Bplace-items%3Acenter%3Bfont%3A15px%20system-ui%2Csans-serif%3Bopacity%3A.7%22%3E%3Cp%3EEnter%20an%20address%20above%20to%20open%20a%20page.%3C%2Fp%3E";
/// How long a script in the page may take.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(15);
/// Console entries kept for the interface and the assistant.
const MAX_CONSOLE: usize = 1000;

/// Installed in every page of the pane before its own scripts run: keeps
/// what the page writes to its console, and its uncaught errors, for
/// [`Browser::console`].
const CONSOLE_HOOK: &str = r#"(function(){
if(window.__quarkConsole)return;
var q=window.__quarkConsole=[];
function add(level,args){try{
q.push({level:level,text:Array.prototype.map.call(args,function(x){
if(typeof x==='string')return x;try{return JSON.stringify(x);}catch(e){return String(x);}
}).join(' ').slice(0,2000),time_ms:Date.now()});
if(q.length>500)q.shift();}catch(e){}}
['log','info','warn','error','debug'].forEach(function(level){
var original=console[level];
console[level]=function(){add(level,arguments);return original.apply(console,arguments);};});
window.addEventListener('error',function(e){
add('error',[e.message+' ('+(e.filename||'')+':'+(e.lineno||0)+')']);});
window.addEventListener('unhandledrejection',function(e){
add('error',['Unhandled promise rejection: '+(e.reason&&e.reason.message||e.reason)]);});
})();"#;

/// Finds the element a tool call names: a reference from the last snapshot,
/// else a CSS selector.
const FIND: &str = r#"function find(target){
var el=document.querySelector('[data-quark-ref="'+String(target).replace(/"/g,'')+'"]');
if(!el){try{el=document.querySelector(target);}catch(e){}}
if(!el)throw new Error('No element matches '+target+'. Take a new snapshot: the page may have changed.');
return el;}
function name(el){
var text=(el.innerText||el.value||el.getAttribute('aria-label')||el.getAttribute('placeholder')||'').trim().replace(/\s+/g,' ').slice(0,60);
return el.tagName.toLowerCase()+(text?' "'+text+'"':'');}"#;

/// Lists what a person could read and operate on the page, and marks each
/// element with a reference.
const SNAPSHOT: &str = r#"function(a){
window.__quarkRef=window.__quarkRef||0;
var items=[];
var nodes=document.querySelectorAll('a[href],button,input,select,textarea,summary,[role=button],[role=link],[role=tab],[role=checkbox],[role=menuitem],[contenteditable=true],h1,h2,h3,label,[onclick]');
for(var i=0;i<nodes.length&&items.length<200;i++){
var el=nodes[i],r=el.getBoundingClientRect(),s=getComputedStyle(el);
if(r.width<1||r.height<1||s.visibility==='hidden'||s.display==='none')continue;
var ref=el.getAttribute('data-quark-ref');
if(!ref){ref='e'+(++window.__quarkRef);el.setAttribute('data-quark-ref',ref);}
items.push({ref:ref,tag:el.tagName.toLowerCase(),role:el.getAttribute('role')||'',type:el.getAttribute('type')||'',
text:(el.innerText||el.getAttribute('aria-label')||el.getAttribute('placeholder')||el.getAttribute('alt')||el.getAttribute('title')||'').trim().replace(/\s+/g,' ').slice(0,120),
value:(el.tagName==='INPUT'||el.tagName==='TEXTAREA'||el.tagName==='SELECT')&&el.type!=='password'?String(el.value).slice(0,120):'',
href:el.getAttribute('href')||'',disabled:!!el.disabled,checked:!!el.checked});}
return {title:document.title,url:location.href,items:items,
text:(document.body?document.body.innerText:'').trim().replace(/\n{3,}/g,'\n\n').slice(0,6000)};}"#;

const CLICK: &str = r#"function(a){
var el=find(a.target);el.scrollIntoView({block:'center',inline:'center'});
var r=el.getBoundingClientRect();
var o={bubbles:true,cancelable:true,view:window,clientX:r.left+r.width/2,clientY:r.top+r.height/2};
['pointerdown','mousedown','pointerup','mouseup'].forEach(function(t){el.dispatchEvent(new MouseEvent(t,o));});
el.click();return 'Clicked '+name(el)+'.';}"#;

const TYPE: &str = r#"function(a){
var el=find(a.target);el.scrollIntoView({block:'center',inline:'center'});el.focus();
if(el.isContentEditable){el.textContent=a.text;}else{
var proto=el.tagName==='TEXTAREA'?HTMLTextAreaElement.prototype:el.tagName==='INPUT'?HTMLInputElement.prototype:null;
var setter=proto&&Object.getOwnPropertyDescriptor(proto,'value');
if(setter&&setter.set){setter.set.call(el,a.text);}else{el.value=a.text;}}
el.dispatchEvent(new Event('input',{bubbles:true}));el.dispatchEvent(new Event('change',{bubbles:true}));
if(a.submit){
['keydown','keypress','keyup'].forEach(function(t){el.dispatchEvent(new KeyboardEvent(t,{key:'Enter',code:'Enter',bubbles:true,cancelable:true}));});
if(el.form){if(el.form.requestSubmit){el.form.requestSubmit();}else{el.form.submit();}}}
return 'Typed into '+name(el)+(a.submit?' and submitted.':'.');}"#;

const PRESS_KEY: &str = r#"function(a){
var el=document.activeElement||document.body;
['keydown','keypress','keyup'].forEach(function(t){el.dispatchEvent(new KeyboardEvent(t,{key:a.key,code:a.key,bubbles:true,cancelable:true}));});
return 'Pressed '+a.key+'.';}"#;

/// Evaluates the assistant's expression in the page.
const EVALUATE: &str = "async function(a){return await (0,eval)(a.script);}";

const DRAIN_CONSOLE: &str =
    "function(a){var q=window.__quarkConsole||[];return q.splice(0,q.length);}";

/// What is known about the pane between calls.
#[derive(Default)]
pub struct Browser {
    data: Mutex<Data>,
    next_call: AtomicU64,
}

#[derive(Default)]
struct Data {
    visible: bool,
    url: String,
    title: String,
    loading: bool,
    console: Vec<ConsoleEntry>,
    /// How much of `console` the assistant has been given already.
    console_seen: usize,
}

fn failed(what: &str, error: impl std::fmt::Display) -> Error {
    Error::other(format!("The browser pane could not {what}: {error}"))
}

fn not_open() -> Error {
    Error::unsupported("The browser pane is not open. Open it from the right-hand rail.")
}

/// `text` as an address: bare hosts get a scheme, anything else is searched
/// for nowhere — it is an error.
pub fn normalize_url(text: &str) -> Result<tauri::Url> {
    let typed = text.trim();
    if typed.is_empty() || typed == BLANK {
        return BLANK
            .parse()
            .map_err(|error| failed("open that address", error));
    }
    let lower = typed.to_ascii_lowercase();
    let with_scheme = if lower.starts_with("http://") || lower.starts_with("https://") {
        typed.to_owned()
    } else if lower.starts_with("localhost")
        || lower.starts_with("127.")
        || lower.starts_with("0.0.0.0")
        || lower.starts_with("[::1]")
        || lower.starts_with("192.168.")
        || lower.starts_with("10.")
    {
        format!("http://{typed}")
    } else if typed.contains("://") {
        return Err(Error::invalid(
            "The browser pane opens http and https addresses only.",
        ));
    } else {
        format!("https://{typed}")
    };
    with_scheme
        .parse()
        .map_err(|_| Error::invalid(format!("\u{201c}{typed}\u{201d} is not a web address.")))
}

/// Whether the pane may load `url`. The IDE's own origin is off limits: a
/// page loaded from it would count as part of the application.
fn allowed(url: &tauri::Url) -> bool {
    let host = url.host_str().unwrap_or("");
    match url.scheme() {
        "http" | "https" => host != "tauri.localhost" && host != "ipc.localhost",
        "about" | "data" | "blob" => true,
        _ => false,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(desktop)]
mod pane {
    use super::*;
    use tauri::{
        LogicalPosition, LogicalSize, Rect, Webview, WebviewUrl,
        webview::{PageLoadEvent, WebviewBuilder},
    };

    use crate::state::AppState;

    fn webview(app: &AppHandle) -> Option<Webview> {
        app.get_webview(LABEL)
    }

    fn rect(bounds: BrowserBounds) -> Rect {
        Rect {
            position: LogicalPosition::new(bounds.x, bounds.y).into(),
            size: LogicalSize::new(bounds.width.max(1.0), bounds.height.max(1.0)).into(),
        }
    }

    impl Browser {
        pub fn state(&self) -> BrowserState {
            let data = self.data.lock();
            BrowserState {
                open: data.visible,
                url: data.url.clone(),
                title: data.title.clone(),
                loading: data.loading,
            }
        }

        fn changed(&self, app: &AppHandle, change: impl FnOnce(&mut Data)) {
            change(&mut self.data.lock());
            let _ = app.emit(events::BROWSER_STATE, self.state());
        }

        /// Show the pane at `bounds` (in the window's logical pixels),
        /// creating it on first use, and load `url` when one is given.
        pub fn show(
            &self,
            app: &AppHandle,
            url: Option<String>,
            bounds: BrowserBounds,
        ) -> Result<BrowserState> {
            let target = url.as_deref().map(normalize_url).transpose()?;
            match webview(app) {
                Some(pane) => {
                    pane.set_bounds(rect(bounds))
                        .map_err(|error| failed("be placed", error))?;
                    pane.show().map_err(|error| failed("be shown", error))?;
                    if let Some(target) = target {
                        pane.navigate(target)
                            .map_err(|error| failed("open that address", error))?;
                    }
                }
                None => {
                    let window = app
                        .get_webview_window("main")
                        .ok_or_else(|| failed("be created", "the main window is gone"))?
                        .as_ref()
                        .window();
                    let start = match target {
                        Some(target) => target,
                        None => START_PAGE
                            .parse()
                            .map_err(|error| failed("be created", error))?,
                    };
                    let builder = WebviewBuilder::new(LABEL, WebviewUrl::External(start))
                        .initialization_script(CONSOLE_HOOK)
                        .on_navigation(allowed)
                        .on_page_load(|pane, payload| {
                            let app = pane.app_handle().clone();
                            let Some(state) = app.try_state::<AppState>() else {
                                return;
                            };
                            let url = payload.url().to_string();
                            let loading = matches!(payload.event(), PageLoadEvent::Started);
                            state.browser.changed(&app, |data| {
                                data.url = if url == BLANK || url.starts_with("data:") {
                                    String::new()
                                } else {
                                    url
                                };
                                data.loading = loading;
                                if loading {
                                    data.title.clear();
                                }
                            });
                        })
                        .on_document_title_changed(|pane, title| {
                            let app = pane.app_handle().clone();
                            if let Some(state) = app.try_state::<AppState>() {
                                state.browser.changed(&app, |data| data.title = title);
                            }
                        });
                    let size = LogicalSize::new(bounds.width.max(1.0), bounds.height.max(1.0));
                    window
                        .add_child(builder, LogicalPosition::new(bounds.x, bounds.y), size)
                        .map_err(|error| failed("be created", error))?;
                }
            }
            self.changed(app, |data| data.visible = true);
            Ok(self.state())
        }

        pub fn hide(&self, app: &AppHandle) -> Result<()> {
            if let Some(pane) = webview(app) {
                pane.hide().map_err(|error| failed("be hidden", error))?;
            }
            self.changed(app, |data| data.visible = false);
            Ok(())
        }

        pub fn set_bounds(&self, app: &AppHandle, bounds: BrowserBounds) -> Result<()> {
            match webview(app) {
                Some(pane) => pane
                    .set_bounds(rect(bounds))
                    .map_err(|error| failed("be placed", error)),
                None => Ok(()),
            }
        }

        pub fn navigate(&self, app: &AppHandle, url: &str) -> Result<()> {
            let target = normalize_url(url)?;
            let pane = webview(app).ok_or_else(not_open)?;
            pane.navigate(target)
                .map_err(|error| failed("open that address", error))
        }

        pub fn back(&self, app: &AppHandle) -> Result<()> {
            let pane = webview(app).ok_or_else(not_open)?;
            pane.eval("history.back()")
                .map_err(|error| failed("go back", error))
        }

        pub fn forward(&self, app: &AppHandle) -> Result<()> {
            let pane = webview(app).ok_or_else(not_open)?;
            pane.eval("history.forward()")
                .map_err(|error| failed("go forward", error))
        }

        pub fn reload(&self, app: &AppHandle) -> Result<()> {
            let pane = webview(app).ok_or_else(not_open)?;
            pane.reload().map_err(|error| failed("reload", error))
        }

        /// Evaluate an expression in the page and return its JSON value.
        async fn eval(&self, pane: &Webview, script: String) -> Result<Value> {
            let (sender, receiver) = tokio::sync::oneshot::channel::<String>();
            let sender = Mutex::new(Some(sender));
            pane.eval_with_callback(script, move |result| {
                if let Some(sender) = sender.lock().take() {
                    let _ = sender.send(result);
                }
            })
            .map_err(|error| failed("run a script in the page", error))?;
            match tokio::time::timeout(SCRIPT_TIMEOUT, receiver).await {
                Ok(Ok(text)) => Ok(serde_json::from_str(&text).unwrap_or(Value::String(text))),
                _ => Err(Error::other(
                    "The page did not answer. It may still be loading.",
                )),
            }
        }

        /// Run `function` (a JavaScript function expression taking one
        /// argument) in the page with `args` and wait for what it returns,
        /// promises included.
        async fn call(&self, app: &AppHandle, function: &str, args: Value) -> Result<Value> {
            let pane = webview(app).ok_or_else(not_open)?;
            let id = self.next_call.fetch_add(1, Ordering::Relaxed) + 1;
            // The result is parked on the page and fetched by polling: a
            // promise cannot be returned through script evaluation.
            let start = format!(
                "(function(){{{FIND}\nvar a={args};window.__quarkCalls=window.__quarkCalls||{{}};\
                 Promise.resolve().then(function(){{return ({function})(a);}}).then(\
                 function(v){{window.__quarkCalls[{id}]={{ok:true,value:v===undefined?null:v}};}},\
                 function(e){{window.__quarkCalls[{id}]={{ok:false,error:String(e&&e.message||e)}};}});\
                 return true;}})()"
            );
            pane.eval(start)
                .map_err(|error| failed("run a script in the page", error))?;
            let fetch = format!(
                "(function(){{var c=window.__quarkCalls||{{}};if(!({id} in c))return null;\
                 var r=c[{id}];delete c[{id}];\
                 try{{return JSON.stringify(r);}}catch(e){{return JSON.stringify({{ok:true,value:String(r.value)}});}}}})()"
            );
            let deadline = Instant::now() + SCRIPT_TIMEOUT;
            loop {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let answer = match self.eval(&pane, fetch.clone()).await? {
                    Value::String(text) => {
                        serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                };
                if answer.is_null() {
                    if Instant::now() > deadline {
                        return Err(Error::other(
                            "The script did not finish in time. The page may have navigated away.",
                        ));
                    }
                    continue;
                }
                return if answer["ok"] == true {
                    Ok(answer["value"].clone())
                } else {
                    Err(Error::other(
                        answer["error"]
                            .as_str()
                            .unwrap_or("The script failed.")
                            .to_owned(),
                    ))
                };
            }
        }

        /// Move what the page has written to its console into Quark's copy.
        async fn collect_console(&self, app: &AppHandle) {
            let Ok(Value::Array(entries)) = self.call(app, DRAIN_CONSOLE, Value::Null).await else {
                return;
            };
            let mut data = self.data.lock();
            for entry in entries {
                data.console.push(ConsoleEntry {
                    level: entry["level"].as_str().unwrap_or("log").to_owned(),
                    text: entry["text"].as_str().unwrap_or("").to_owned(),
                    time_ms: entry["time_ms"].as_u64().unwrap_or_else(now_ms),
                });
            }
            if data.console.len() > MAX_CONSOLE {
                let excess = data.console.len() - MAX_CONSOLE;
                data.console.drain(..excess);
                data.console_seen = data.console_seen.saturating_sub(excess);
            }
        }

        /// Everything the page's console has said, for the interface.
        pub async fn console(&self, app: &AppHandle) -> Vec<ConsoleEntry> {
            self.collect_console(app).await;
            self.data.lock().console.clone()
        }

        /// The console entries the assistant has not seen yet, as text.
        pub async fn console_report(&self, app: &AppHandle) -> Result<String> {
            webview(app).ok_or_else(not_open)?;
            self.collect_console(app).await;
            let mut data = self.data.lock();
            let fresh: Vec<String> = data.console[data.console_seen.min(data.console.len())..]
                .iter()
                .map(|entry| format!("[{}] {}", entry.level, entry.text))
                .collect();
            data.console_seen = data.console.len();
            Ok(if fresh.is_empty() {
                "The console has no new messages.".to_owned()
            } else {
                fresh.join("\n")
            })
        }

        /// An outline of the page for the assistant.
        pub async fn snapshot(&self, app: &AppHandle) -> Result<String> {
            let page = self.call(app, SNAPSHOT, Value::Null).await?;
            Ok(format_snapshot(&page))
        }

        pub async fn click(&self, app: &AppHandle, target: &str) -> Result<String> {
            let done = self.call(app, CLICK, json!({ "target": target })).await?;
            Ok(done.as_str().unwrap_or("Clicked.").to_owned())
        }

        pub async fn type_text(
            &self,
            app: &AppHandle,
            target: &str,
            text: &str,
            submit: bool,
        ) -> Result<String> {
            let done = self
                .call(
                    app,
                    TYPE,
                    json!({ "target": target, "text": text, "submit": submit }),
                )
                .await?;
            Ok(done.as_str().unwrap_or("Typed.").to_owned())
        }

        pub async fn press_key(&self, app: &AppHandle, key: &str) -> Result<String> {
            let done = self.call(app, PRESS_KEY, json!({ "key": key })).await?;
            Ok(done.as_str().unwrap_or("Pressed.").to_owned())
        }

        pub async fn evaluate(&self, app: &AppHandle, script: &str) -> Result<String> {
            let value = self
                .call(app, EVALUATE, json!({ "script": script }))
                .await?;
            Ok(serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()))
        }

        /// Wait until the page has stopped loading, or `limit` has passed.
        pub async fn settle(&self, limit: Duration) {
            let deadline = Instant::now() + limit;
            // A navigation needs a moment before it reports that it began.
            tokio::time::sleep(Duration::from_millis(150)).await;
            while self.data.lock().loading && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// Whether the pane exists.
        pub fn is_open(&self, app: &AppHandle) -> bool {
            webview(app).is_some() && self.data.lock().visible
        }
    }
}

#[cfg(not(desktop))]
mod pane {
    //! Phones and tablets have one webview per window; there is no pane.

    use super::*;

    fn unavailable<T>() -> Result<T> {
        Err(Error::unsupported(
            "The browser pane is not available on this device.",
        ))
    }

    impl Browser {
        pub fn state(&self) -> BrowserState {
            BrowserState::default()
        }

        pub fn show(
            &self,
            _app: &AppHandle,
            _url: Option<String>,
            _bounds: BrowserBounds,
        ) -> Result<BrowserState> {
            unavailable()
        }

        pub fn hide(&self, _app: &AppHandle) -> Result<()> {
            Ok(())
        }

        pub fn set_bounds(&self, _app: &AppHandle, _bounds: BrowserBounds) -> Result<()> {
            Ok(())
        }

        pub fn navigate(&self, _app: &AppHandle, _url: &str) -> Result<()> {
            unavailable()
        }

        pub fn back(&self, _app: &AppHandle) -> Result<()> {
            unavailable()
        }

        pub fn forward(&self, _app: &AppHandle) -> Result<()> {
            unavailable()
        }

        pub fn reload(&self, _app: &AppHandle) -> Result<()> {
            unavailable()
        }

        pub async fn console(&self, _app: &AppHandle) -> Vec<ConsoleEntry> {
            Vec::new()
        }

        pub async fn console_report(&self, _app: &AppHandle) -> Result<String> {
            unavailable()
        }

        pub async fn snapshot(&self, _app: &AppHandle) -> Result<String> {
            unavailable()
        }

        pub async fn click(&self, _app: &AppHandle, _target: &str) -> Result<String> {
            unavailable()
        }

        pub async fn type_text(
            &self,
            _app: &AppHandle,
            _target: &str,
            _text: &str,
            _submit: bool,
        ) -> Result<String> {
            unavailable()
        }

        pub async fn press_key(&self, _app: &AppHandle, _key: &str) -> Result<String> {
            unavailable()
        }

        pub async fn evaluate(&self, _app: &AppHandle, _script: &str) -> Result<String> {
            unavailable()
        }

        pub async fn settle(&self, _limit: Duration) {}

        pub fn is_open(&self, _app: &AppHandle) -> bool {
            false
        }
    }
}

/// The page outline the assistant reads: title, address, the elements it
/// can refer to and the visible text.
fn format_snapshot(page: &Value) -> String {
    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or("").to_owned();
    let mut out = format!(
        "Page: {}\nURL: {}\n",
        text(page, "title"),
        text(page, "url")
    );
    let items = page["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        out.push_str("\nThe page has no interactive elements.\n");
    } else {
        out.push_str("\nElements:\n");
    }
    for item in &items {
        let tag = text(item, "tag");
        let role = text(item, "role");
        let kind = match (tag.as_str(), role.as_str()) {
            (_, role) if !role.is_empty() => role.to_owned(),
            ("a", _) => "link".to_owned(),
            ("h1" | "h2" | "h3", _) => "heading".to_owned(),
            ("input", _) => match text(item, "type").as_str() {
                "" => "input".to_owned(),
                kind => format!("input({kind})"),
            },
            (tag, _) => tag.to_owned(),
        };
        out.push_str(&format!("[{}] {kind}", text(item, "ref")));
        let label = text(item, "text");
        if !label.is_empty() {
            out.push_str(&format!(" \"{label}\""));
        }
        let value = text(item, "value");
        if !value.is_empty() {
            out.push_str(&format!(" = \"{value}\""));
        }
        let href = text(item, "href");
        if !href.is_empty() && kind == "link" {
            out.push_str(&format!(" \u{2192} {href}"));
        }
        if item["checked"] == true {
            out.push_str(" (checked)");
        }
        if item["disabled"] == true {
            out.push_str(" (disabled)");
        }
        out.push('\n');
    }
    let body = text(page, "text");
    if !body.is_empty() {
        out.push_str(&format!("\nText:\n{body}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_completed_and_confined_to_the_web() {
        let url = |text: &str| normalize_url(text).map(|url| url.to_string());
        assert_eq!(url("localhost:3000").unwrap(), "http://localhost:3000/");
        assert_eq!(
            url(" 127.0.0.1:8080/app ").unwrap(),
            "http://127.0.0.1:8080/app"
        );
        assert_eq!(url("example.org/docs").unwrap(), "https://example.org/docs");
        assert_eq!(url("http://example.org").unwrap(), "http://example.org/");
        assert_eq!(url("").unwrap(), "about:blank");
        assert!(url("file:///etc/passwd").is_err());
        assert!(url("tauri://localhost").is_err());

        let allows = |text: &str| allowed(&text.parse().unwrap());
        assert!(allows("https://example.org/"));
        assert!(allows("http://localhost:3000/"));
        assert!(allows("about:blank"));
        assert!(!allows("tauri://localhost/"));
        assert!(!allows("http://tauri.localhost/"));
        assert!(!allows("file:///etc/passwd"));
    }

    #[test]
    fn snapshots_read_like_an_outline() {
        let page = json!({
            "title": "Sign in", "url": "http://localhost:3000/login",
            "items": [
                { "ref": "e1", "tag": "h1", "text": "Welcome back" },
                { "ref": "e2", "tag": "input", "type": "email", "text": "Email", "value": "ada@example.org" },
                { "ref": "e3", "tag": "input", "type": "checkbox", "text": "Remember me", "checked": true },
                { "ref": "e4", "tag": "button", "text": "Sign in", "disabled": true },
                { "ref": "e5", "tag": "a", "text": "Forgot?", "href": "/reset" },
                { "ref": "e6", "tag": "div", "role": "tab", "text": "Team" },
            ],
            "text": "Welcome back\nSign in to continue.",
        });
        assert_eq!(
            format_snapshot(&page),
            "Page: Sign in\nURL: http://localhost:3000/login\n\nElements:\n\
             [e1] heading \"Welcome back\"\n\
             [e2] input(email) \"Email\" = \"ada@example.org\"\n\
             [e3] input(checkbox) \"Remember me\" (checked)\n\
             [e4] button \"Sign in\" (disabled)\n\
             [e5] link \"Forgot?\" \u{2192} /reset\n\
             [e6] tab \"Team\"\n\
             \nText:\nWelcome back\nSign in to continue.\n"
        );
        assert!(
            format_snapshot(&json!({ "title": "", "url": "about:blank", "items": [] }))
                .contains("no interactive elements")
        );
    }
}
