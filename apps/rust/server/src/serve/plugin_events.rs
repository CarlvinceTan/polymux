//! Delivers plugin events: a message reaching the chat and a turn ending, read from the store's event queue and posted
//! to subscribed services at most once, in no promised order. A slow or stopped plugin misses events; nothing waits.

use super::hotpath::{Event, Events};
use super::plugin_service::PluginHost;
use super::plugins_api;
use crate::State;
use std::sync::Arc;
use std::time::Duration;

/// How often the queue is read, how long a plugin has to take an event, and how many deliveries run at once.
const POLL: Duration = Duration::from_millis(250);
const WAIT: Duration = Duration::from_secs(3);
const DELIVERIES: usize = 16;

pub(crate) fn start(state: State, host: Arc<PluginHost>) {
    let (events, mut queue) = Events::new();
    let reader = state.clone();
    let channels = host.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let taken = {
                let store = reader.lock().unwrap();
                let keep = plugins_api::has_subscribers(&store) || store.has_channel_links();
                store.take_plugin_events(keep).unwrap_or_default()
            };
            for queued in taken {
                if queued.kind == plugins_api::EVENT_MESSAGE_CREATED && queued.role == "assistant" {
                    super::channel_api::deliver(&reader, &channels, &queued.thread, &queued.item);
                }
                let Some(event) = event_of(queued) else {
                    continue;
                };
                events.enqueue(event);
            }
        }
    });
    tokio::spawn(async move {
        let slots = Arc::new(tokio::sync::Semaphore::new(DELIVERIES));
        while let Some(event) = queue.recv().await {
            let body = serde_json::to_string(&event).unwrap_or_default();
            for hook in plugins_api::ready_hooks(&state, event.event, &event.chat, true) {
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let (host, body) = (host.clone(), body.clone());
                tokio::spawn(async move {
                    let _ = host.post_hook(&hook.plugin, "/events", body, WAIT).await;
                    drop(slot);
                });
            }
        }
    });
}

fn event_of(queued: polymux_store::PluginEvent) -> Option<Event> {
    let event = match queued.kind.as_str() {
        plugins_api::EVENT_MESSAGE_CREATED => plugins_api::EVENT_MESSAGE_CREATED,
        plugins_api::EVENT_TURN_FINISHED => plugins_api::EVENT_TURN_FINISHED,
        _ => return None,
    };
    let finished = event == plugins_api::EVENT_TURN_FINISHED;
    Some(Event {
        event,
        chat: queued.thread,
        agent: queued.agent,
        run: if finished { queued.item.clone() } else { String::new() },
        message: if finished { String::new() } else { queued.item },
        role: queued.role,
        status: queued.status,
    })
}
