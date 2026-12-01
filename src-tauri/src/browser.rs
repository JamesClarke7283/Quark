// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The embedded browser pane: a second native webview inside the main
//! window that shows the web application under test.
//!
//! The pane is not part of the IDE's interface. It displays other people's
//! pages, and those pages get no access to Quark: the pane's webview has no
//! capability, and it refuses to load the IDE's own origin.
//!
//! To let the assistant look at a page and operate it, and to let the user
//! pin notes to what the page shows, the backend evaluates the small
//! scripts below **inside that page**. They are the one exception to the
//! rule that Quark contains no JavaScript; they never run in the IDE's own
//! webview and are kept as small as the job allows.
//!
//! Whatever those scripts report comes from the page, and a page can say
//! anything: a note pinned to it reaches the assistant only after the user
//! has seen it in the browser panel and sent it.

// Some of what is named here is only for the pane itself, which phones and
// tablets do not have.
#[cfg_attr(not(desktop), allow(unused_imports))]
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
#[cfg_attr(not(desktop), allow(unused_imports))]
use quark_protocol::{
    Error, Result,
    browser::{Annotations, BrowserBounds, BrowserState, ConsoleEntry, PageAnnotation},
    events,
};
#[cfg_attr(not(desktop), allow(unused_imports))]
use serde_json::{Value, json};
#[cfg_attr(not(desktop), allow(unused_imports))]
use tauri::{AppHandle, Emitter, Manager};

/// The label of the pane's webview.
const LABEL: &str = "browser";
const BLANK: &str = "about:blank";
/// How long a script in the page may take.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(15);
/// Console entries kept for the interface and the assistant.
const MAX_CONSOLE: usize = 1000;
/// Notes kept; more than anybody pins by hand.
const MAX_NOTES: usize = 100;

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
var el=null;
try{el=document.querySelector('[data-quark-ref="'+String(target).replace(/["\\]/g,'')+'"]');}catch(e){}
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

/// Lets the user pin notes to the page. While `a.on`, the element under
/// the pointer is outlined and a click asks for a note instead of doing
/// what clicks do; each note leaves a numbered mark on its element. The
/// overlay lives in a shadow tree of its own, in the colours handed in
/// (`a.color`, `a.ink`: the IDE's accent), and Escape leaves the mode.
const ANNOTATE: &str = r#"function(a){
var d=document,w=window,S=w.__quarkNotes;
if(!S){
S=w.__quarkNotes={on:false,next:1,fresh:[],marks:[],box:null};
var host=d.createElement('div');
host.style.cssText='all:initial;position:absolute;left:0;top:0;width:0;height:0;z-index:2147483647';
var root=host.attachShadow({mode:'open'});
root.innerHTML='<style>*{box-sizing:border-box;font:500 13px/1.4 system-ui,sans-serif}'+
'.hover{position:absolute;pointer-events:none;display:none;border:2px solid var(--c);border-radius:4px;background:color-mix(in srgb,var(--c) 16%,transparent)}'+
'.mark{position:absolute;min-width:22px;height:22px;padding:0 6px;border-radius:11px;display:flex;align-items:center;justify-content:center;transform:translate(-50%,-50%);background:var(--c);color:var(--i);font-weight:700;box-shadow:0 1px 5px rgba(0,0,0,.45);cursor:default}'+
'.box{position:absolute;width:280px;padding:10px;border-radius:14px;border:2px solid var(--c);background:#fff;color:#111;box-shadow:0 8px 28px rgba(0,0,0,.35)}'+
'textarea{display:block;width:100%;min-height:58px;resize:vertical;padding:6px 8px;border:1px solid #bbb;border-radius:8px;outline:none;background:#fff;color:#111}'+
'textarea:focus{border-color:var(--c)}.row{display:flex;justify-content:flex-end;gap:6px;margin-top:8px}'+
'button{border:0;border-radius:999px;padding:6px 14px;cursor:pointer;background:transparent;color:#333}'+
'button.ok{background:var(--c);color:var(--i);font-weight:700}</style><div class="hover"></div>';
(d.body||d.documentElement).appendChild(host);
var hoverBox=root.querySelector('.hover');
function rect(el){var r=el.getBoundingClientRect();return {x:r.left+w.scrollX,y:r.top+w.scrollY,w:r.width,h:r.height};}
function sel(el){
if(el===d.documentElement)return 'html';
if(el.id&&d.querySelectorAll('#'+CSS.escape(el.id)).length===1)return '#'+CSS.escape(el.id);
var parts=[];
while(el&&el.nodeType===1&&el!==d.documentElement&&parts.length<16){
var t=el.localName;
if(el===d.body){parts.unshift('body');break;}
if(el.id){parts.unshift(t+'#'+CSS.escape(el.id));break;}
var i=1,more=false,s=el;while((s=s.previousElementSibling)){if(s!==host&&s.localName===t)i++;}
s=el;while((s=s.nextElementSibling)){if(s!==host&&s.localName===t){more=true;break;}}
parts.unshift(i>1||more?t+':nth-of-type('+i+')':t);el=el.parentElement;}
return parts.join(' > ');}
function desc(el){
var c=(typeof el.className==='string'?el.className:'').trim().split(/\s+/).filter(Boolean).slice(0,3);
return el.localName+(el.id?'#'+el.id:'')+(c.length?'.'+c.join('.'):'');}
function said(el){if(el===d.documentElement||el===d.body)return '';return (el.innerText||el.value||el.getAttribute('aria-label')||el.getAttribute('alt')||el.getAttribute('placeholder')||'').trim().replace(/\s+/g,' ').slice(0,120);}
function hover(el){
if(!el){hoverBox.style.display='none';return;}
var r=rect(el);hoverBox.style.cssText='display:block;left:'+r.x+'px;top:'+r.y+'px;width:'+r.w+'px;height:'+r.h+'px';}
function place(){S.marks.forEach(function(m){
if(!m.el.isConnected){m.node.style.display='none';return;}
var r=rect(m.el);m.node.style.display='';m.node.style.left=Math.max(r.x,13)+'px';m.node.style.top=Math.max(r.y,13)+'px';});}
function close(){if(S.box){S.box.remove();S.box=null;}}
function ask(el){
close();hover(el);
var r=rect(el),b=d.createElement('div');b.className='box';
b.innerHTML='<textarea placeholder="What about this?"></textarea><div class="row"><button class="no">Cancel</button><button class="ok">Add note</button></div>';
var left=Math.max(w.scrollX+8,Math.min(r.x,w.scrollX+d.documentElement.clientWidth-288));
var top=r.y+r.h+8;if(top+140>w.scrollY+w.innerHeight)top=Math.max(w.scrollY+8,r.y-148);
b.style.left=left+'px';b.style.top=top+'px';root.appendChild(b);S.box=b;
var t=b.querySelector('textarea');t.focus();
function add(){
var note=t.value.trim();if(!note){t.focus();return;}
var n=S.next++,m=d.createElement('div');m.className='mark';m.textContent=n;m.title=note;root.appendChild(m);
S.marks.push({n:n,el:el,node:m});
S.fresh.push({number:n,note:note.slice(0,2000),url:location.href,selector:sel(el),element:desc(el),text:said(el)});
close();hover(null);place();}
b.querySelector('.ok').onclick=add;
b.querySelector('.no').onclick=function(){close();hover(null);};
t.onkeydown=function(e){e.stopPropagation();
if(e.key==='Enter'&&!e.shiftKey){e.preventDefault();add();}else if(e.key==='Escape'){close();hover(null);}};}
S.stop=function(){S.on=false;close();hover(null);d.documentElement.style.cursor='';};
function ours(e){return e.target===host;}
d.addEventListener('mousemove',function(e){if(S.on&&!S.box&&!ours(e))hover(e.target);},true);
['pointerdown','mousedown','pointerup','mouseup','click','dblclick','contextmenu'].forEach(function(type){
d.addEventListener(type,function(e){
if(!S.on||ours(e))return;
e.preventDefault();e.stopPropagation();e.stopImmediatePropagation();
if(type==='click'&&e.target&&e.target.nodeType===1)ask(e.target);},true);});
d.addEventListener('keydown',function(e){
if(S.on&&e.key==='Escape'&&!ours(e)){if(S.box){close();hover(null);}else{S.stop();}}},true);
w.addEventListener('scroll',place,true);w.addEventListener('resize',place);
S.forget=function(n){S.marks=S.marks.filter(function(m){if(!n||m.n===n){m.node.remove();return false;}return true;});};
S.host=host;}
S.host.style.setProperty('--c',a.color||'#6750a4');S.host.style.setProperty('--i',a.ink||'#ffffff');
if(a.next>S.next)S.next=a.next;
if(a.on){S.on=true;d.documentElement.style.cursor='crosshair';}else{S.stop();}
return true;}"#;

/// Hands over the notes pinned since the last time, and whether more are
/// being taken.
const COLLECT_NOTES: &str = "function(a){var S=window.__quarkNotes;if(!S)return {on:false,fresh:[]};\
     return {on:S.on,fresh:S.fresh.splice(0,S.fresh.length)};}";

/// Takes the mark of one note off the page; of all of them for number 0.
const FORGET_NOTES: &str =
    "function(a){var S=window.__quarkNotes;if(S)S.forget(a.number);return true;}";

/// What is known about the pane between calls.
#[derive(Default)]
pub struct Browser {
    data: Mutex<Data>,
    next_call: AtomicU64,
}

#[derive(Default)]
struct Data {
    /// The browser panel is showing and wants the pane in view.
    visible: bool,
    /// Where the panel last asked for the pane.
    bounds: Option<BrowserBounds>,
    url: String,
    title: String,
    loading: bool,
    console: Vec<ConsoleEntry>,
    /// How much of `console` the assistant has been given already.
    console_seen: usize,
    /// The notes the user pinned to pages, oldest first.
    notes: Vec<PageAnnotation>,
    /// The number the next note gets.
    next_note: u32,
    /// The page takes notes: a click pins one.
    picking: bool,
}

fn failed(what: &str, error: impl std::fmt::Display) -> Error {
    Error::other(format!("The browser pane could not {what}: {error}"))
}

fn not_open() -> Error {
    Error::unsupported("The browser pane is not open. Open it from the right-hand rail.")
}

fn no_page() -> Error {
    Error::unsupported("No page is open in the browser pane yet. Enter an address first.")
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
    let url: tauri::Url = with_scheme
        .parse()
        .map_err(|_| Error::invalid(format!("\u{201c}{typed}\u{201d} is not a web address.")))?;
    if !allowed(&url) {
        return Err(Error::invalid(
            "That address belongs to Quark and cannot be opened in the browser pane.",
        ));
    }
    Ok(url)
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
    #[cfg(not(target_os = "linux"))]
    use tauri::Rect;
    use tauri::{
        LogicalPosition, LogicalSize, Webview, WebviewUrl,
        webview::{PageLoadEvent, WebviewBuilder},
    };

    use crate::state::AppState;

    fn webview(app: &AppHandle) -> Option<Webview> {
        app.get_webview(LABEL)
    }

    /// Put the pane at `bounds` of the window.
    #[cfg(not(target_os = "linux"))]
    fn place(pane: &Webview, bounds: BrowserBounds) -> Result<()> {
        pane.set_bounds(Rect {
            position: LogicalPosition::new(bounds.x, bounds.y).into(),
            size: LogicalSize::new(bounds.width.max(1.0), bounds.height.max(1.0)).into(),
        })
        .map_err(|error| failed("be placed", error))
    }

    /// Put the pane at `bounds` of the window.
    ///
    /// GTK lays the web views of a window out one below the other, each
    /// taking an equal share: the position and size Tauri is given for a
    /// second web view mean nothing there. The pane is therefore moved
    /// into a `GtkOverlay` above the interface, where margins and a size
    /// request say where it is.
    #[cfg(target_os = "linux")]
    fn place(pane: &Webview, bounds: BrowserBounds) -> Result<()> {
        use gtk::prelude::*;

        /// Move `pane` out of the window's column and over the web view
        /// beside it. Done once; afterwards its parent is the overlay.
        fn float(pane: &gtk::Widget) {
            let Some(parent) = pane.parent() else { return };
            let Ok(column) = parent.downcast::<gtk::Box>() else {
                return;
            };
            let children = column.children();
            // The interface is the other web view in the column.
            let Some(index) = children
                .iter()
                .position(|child| child != pane && child.type_() == pane.type_())
            else {
                return;
            };
            let interface = children[index].clone();
            let focused = interface.has_focus();
            let overlay = gtk::Overlay::new();
            column.remove(pane);
            column.remove(&interface);
            overlay.add(&interface);
            overlay.add_overlay(pane);
            column.pack_start(&overlay, true, true, 0);
            column.reorder_child(&overlay, i32::try_from(index).unwrap_or(0));
            overlay.show();
            if focused {
                interface.grab_focus();
            }
        }

        pane.with_webview(move |platform| {
            let widget: gtk::Widget = platform.inner().upcast();
            float(&widget);
            widget.set_halign(gtk::Align::Start);
            widget.set_valign(gtk::Align::Start);
            widget.set_margin_start(bounds.x.round().max(0.0) as i32);
            widget.set_margin_top(bounds.y.round().max(0.0) as i32);
            widget.set_size_request(
                bounds.width.round().max(1.0) as i32,
                bounds.height.round().max(1.0) as i32,
            );
        })
        .map_err(|error| failed("be placed", error))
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

        /// Create the pane's webview at `bounds`, opening `target`.
        fn create(
            &self,
            app: &AppHandle,
            target: tauri::Url,
            bounds: BrowserBounds,
        ) -> Result<Webview> {
            // The window itself, not "the window of its webview": with a
            // second webview in it that question has no answer.
            let window = app
                .get_window("main")
                .ok_or_else(|| failed("be created", "the main window is gone"))?;
            let builder = WebviewBuilder::new(LABEL, WebviewUrl::External(target))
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
                        data.url = if url == BLANK { String::new() } else { url };
                        data.loading = loading;
                        if loading {
                            data.title.clear();
                            // A new page knows nothing of taking notes.
                            data.picking = false;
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
            let pane = window
                .add_child(builder, LogicalPosition::new(bounds.x, bounds.y), size)
                .map_err(|error| failed("be created", error))?;
            #[cfg(target_os = "linux")]
            place(&pane, bounds)?;
            Ok(pane)
        }

        /// The browser panel is in view with room for the pane at `bounds`
        /// (the window's logical pixels). An existing pane moves there and
        /// shows; `url`, when given, is opened. Without a page there is no
        /// pane yet: the panel draws its own invitation until an address
        /// is entered.
        pub fn show(
            &self,
            app: &AppHandle,
            url: Option<String>,
            bounds: BrowserBounds,
        ) -> Result<BrowserState> {
            let target = url.as_deref().map(normalize_url).transpose()?;
            {
                let mut data = self.data.lock();
                data.visible = true;
                data.bounds = Some(bounds);
            }
            match (webview(app), target) {
                (Some(pane), target) => {
                    place(&pane, bounds)?;
                    pane.show().map_err(|error| failed("be shown", error))?;
                    if let Some(target) = target {
                        pane.navigate(target)
                            .map_err(|error| failed("open that address", error))?;
                    }
                }
                (None, Some(target)) => {
                    self.create(app, target, bounds)?;
                }
                (None, None) => {}
            }
            let _ = app.emit(events::BROWSER_STATE, self.state());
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
            self.data.lock().bounds = Some(bounds);
            match webview(app) {
                Some(pane) => place(&pane, bounds),
                None => Ok(()),
            }
        }

        /// Open an address. The first one creates the pane, where the panel
        /// last made room for it.
        pub fn navigate(&self, app: &AppHandle, url: &str) -> Result<()> {
            let target = normalize_url(url)?;
            if let Some(pane) = webview(app) {
                return pane
                    .navigate(target)
                    .map_err(|error| failed("open that address", error));
            }
            let (bounds, visible) = {
                let data = self.data.lock();
                (data.bounds, data.visible)
            };
            let pane = self.create(app, target, bounds.ok_or_else(not_open)?)?;
            if !visible {
                // The panel was covered or closed meanwhile.
                pane.hide().map_err(|error| failed("be hidden", error))?;
            }
            Ok(())
        }

        pub fn back(&self, app: &AppHandle) -> Result<()> {
            let pane = webview(app).ok_or_else(no_page)?;
            pane.eval("history.back()")
                .map_err(|error| failed("go back", error))
        }

        pub fn forward(&self, app: &AppHandle) -> Result<()> {
            let pane = webview(app).ok_or_else(no_page)?;
            pane.eval("history.forward()")
                .map_err(|error| failed("go forward", error))
        }

        pub fn reload(&self, app: &AppHandle) -> Result<()> {
            let pane = webview(app).ok_or_else(no_page)?;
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
            let pane = webview(app).ok_or_else(no_page)?;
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
            if webview(app).is_none() {
                return Err(if self.is_open(app) {
                    no_page()
                } else {
                    not_open()
                });
            }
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

        /// Let the user pin notes to the page, or stop: while `on`, a
        /// click on the page asks for a note instead of doing what clicks
        /// do. `color` and `ink` are the colours of the marks.
        pub async fn annotate(
            &self,
            app: &AppHandle,
            on: bool,
            color: &str,
            ink: &str,
        ) -> Result<Annotations> {
            if webview(app).is_none() {
                return Err(if self.is_open(app) {
                    no_page()
                } else {
                    not_open()
                });
            }
            let next = self.data.lock().next_note.max(1);
            self.call(
                app,
                ANNOTATE,
                json!({ "on": on, "next": next, "color": color, "ink": ink }),
            )
            .await?;
            self.data.lock().picking = on;
            Ok(self.annotations(app).await)
        }

        /// The notes pinned so far, with those the page has taken since
        /// the last time added.
        pub async fn annotations(&self, app: &AppHandle) -> Annotations {
            let found = match webview(app) {
                Some(_) => self.call(app, COLLECT_NOTES, Value::Null).await.ok(),
                None => None,
            };
            let mut data = self.data.lock();
            match found {
                Some(found) => {
                    data.picking = found["on"].as_bool().unwrap_or(false);
                    for note in found["fresh"].as_array().into_iter().flatten() {
                        if data.notes.len() >= MAX_NOTES {
                            break;
                        }
                        // Whatever a page hands over is cut to size.
                        let text = |key: &str, limit: usize| -> String {
                            note[key]
                                .as_str()
                                .unwrap_or("")
                                .chars()
                                .take(limit)
                                .collect()
                        };
                        let written = text("note", 2000);
                        if written.trim().is_empty() {
                            continue;
                        }
                        let number = data.next_note.max(1);
                        data.next_note = number + 1;
                        data.notes.push(PageAnnotation {
                            number: note["number"]
                                .as_u64()
                                .and_then(|given| u32::try_from(given).ok())
                                .filter(|given| *given == number)
                                .unwrap_or(number),
                            note: written,
                            url: text("url", 2000),
                            selector: text("selector", 400),
                            element: text("element", 200),
                            text: text("text", 200),
                        });
                    }
                }
                // No page, or one that does not answer: nothing is taking
                // notes.
                None => data.picking = false,
            }
            Annotations {
                picking: data.picking,
                notes: data.notes.clone(),
            }
        }

        /// Drop the note with `number`, or every note for 0, and take its
        /// mark off the page if the page is still the one it was pinned to.
        pub async fn forget_annotation(&self, app: &AppHandle, number: u32) -> Annotations {
            self.data
                .lock()
                .notes
                .retain(|note| number != 0 && note.number != number);
            if webview(app).is_some() {
                let _ = self
                    .call(app, FORGET_NOTES, json!({ "number": number }))
                    .await;
            }
            self.annotations(app).await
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

        /// Whether the browser panel is in view, with room for the pane.
        pub fn is_open(&self, _app: &AppHandle) -> bool {
            let data = self.data.lock();
            data.visible && data.bounds.is_some()
        }

        /// Whether a page has been opened in the pane.
        pub fn has_page(&self, app: &AppHandle) -> bool {
            webview(app).is_some()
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

        pub async fn annotate(
            &self,
            _app: &AppHandle,
            _on: bool,
            _color: &str,
            _ink: &str,
        ) -> Result<Annotations> {
            unavailable()
        }

        pub async fn annotations(&self, _app: &AppHandle) -> Annotations {
            Annotations::default()
        }

        pub async fn forget_annotation(&self, _app: &AppHandle, _number: u32) -> Annotations {
            Annotations::default()
        }

        pub async fn settle(&self, _limit: Duration) {}

        pub fn is_open(&self, _app: &AppHandle) -> bool {
            false
        }

        pub fn has_page(&self, _app: &AppHandle) -> bool {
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
        assert!(url("http://tauri.localhost/index.html").is_err());
        assert!(url("https://ipc.localhost/").is_err());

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
