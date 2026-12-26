//! Which of PipeWire's outputs the system's choice is at the moment.
//!
//! A stream that follows the system's choice is not told where it ends
//! up. PipeWire keeps the choice as a note, `default.audio.sink`, on an
//! object called "default": this asks for it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::channel;
use std::time::Duration;

use pipewire as pw;
use pw::context::ContextRc;
use pw::core::PW_ID_CORE;
use pw::main_loop::MainLoopRc;
use pw::metadata::Metadata;
use pw::types::ObjectType;

/// The name of the output the system would choose, as PipeWire's list of
/// outputs has it. `None` if PipeWire does not say within a second.
pub fn default_sink() -> Option<String> {
    let (tx, rx) = channel();
    // Asked on a thread of its own, so that a server that does not
    // answer costs a second and no more.
    std::thread::Builder::new()
        .name("rustyamp-route".into())
        .spawn(move || {
            let _ = tx.send(ask());
        })
        .ok()?;
    rx.recv_timeout(Duration::from_secs(1)).ok().flatten()
}

fn ask() -> Option<String> {
    // Counted by the library itself, and never taken back: it stays
    // ready whatever else comes and goes.
    // SAFETY: called with no arguments to change, as it may be.
    unsafe { pw::sys::pw_init(std::ptr::null_mut(), std::ptr::null_mut()) };
    let mainloop = MainLoopRc::new(None).ok()?;
    let context = ContextRc::new(&mainloop, None).ok()?;
    let core = context.connect_rc(None).ok()?;
    let registry = core.get_registry_rc().ok()?;

    let found: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let kept: Rc<RefCell<Vec<(Metadata, pw::metadata::MetadataListener)>>> = Rc::new(RefCell::new(Vec::new()));
    // The list of what there is comes first; the notes on an object
    // come once it has been taken hold of, so there are two rounds.
    let rounds = Rc::new(Cell::new(0u8));
    let waiting = Rc::new(Cell::new(core.sync(0).ok()?));

    let _core_listener = core
        .add_listener_local()
        .done({
            let (mainloop, core, rounds, waiting, kept) =
                (mainloop.clone(), core.clone(), rounds.clone(), waiting.clone(), kept.clone());
            move |id, seq| {
                if id != PW_ID_CORE || seq != waiting.get() {
                    return;
                }
                rounds.set(rounds.get() + 1);
                if rounds.get() == 1 && !kept.borrow().is_empty() {
                    if let Ok(next) = core.sync(0) {
                        waiting.set(next);
                        return;
                    }
                }
                mainloop.quit();
            }
        })
        .register();
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (registry, found, kept) = (registry.clone(), found.clone(), kept.clone());
            move |global| {
                if global.type_ != ObjectType::Metadata {
                    return;
                }
                if !global.props.is_some_and(|props| props.get("metadata.name") == Some("default")) {
                    return;
                }
                let Ok(metadata) = registry.bind::<Metadata, _>(global) else { return };
                let found = found.clone();
                let listener = metadata
                    .add_listener_local()
                    .property(move |_subject, key, _kind, value| {
                        if key == Some("default.audio.sink") {
                            // `{"name":"alsa_output.…"}`
                            let name = value
                                .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
                                .and_then(|value| value["name"].as_str().map(str::to_owned));
                            *found.borrow_mut() = name;
                        }
                        0
                    })
                    .register();
                kept.borrow_mut().push((metadata, listener));
            }
        })
        .register();
    mainloop.run();
    let name = found.borrow_mut().take();
    name
}
