//! Events from another thread to one Lua reader task. The reader arms an
//! external task; the next events resolve it as one batch (an array), and
//! nil tells it the stream is over. Events that arrive while no task is
//! armed queue until the next arm.

use crate::lua::LuaResumeSink;
use mlua::prelude::{LuaUserData, LuaUserDataMethods};
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio_util::sync::{CancellationToken, DropGuard};

/// An event a stream delivers to Lua.
pub trait StreamEvent: Send + 'static {
    /// Fold `next` into `self` when both can reach Lua as one event, or hand
    /// it back.
    fn merge(&mut self, next: Self) -> Option<Self>
    where
        Self: Sized,
    {
        Some(next)
    }

    fn into_lua(self, lua: &mlua::Lua) -> mlua::Result<mlua::Value>;
}

impl StreamEvent for serde_json::Value {
    fn into_lua(self, lua: &mlua::Lua) -> mlua::Result<mlua::Value> {
        crate::lua::value::from_json(lua, &self)
    }
}

/// Shared between the producer and the Lua-facing arm and close calls.
pub struct EventStream<E> {
    queue: Arc<Mutex<Queue<E>>>,
    drained: Arc<tokio::sync::Notify>,
    sink: LuaResumeSink,
}

impl<E> Clone for EventStream<E> {
    fn clone(&self) -> Self {
        Self {
            queue: Arc::clone(&self.queue),
            drained: Arc::clone(&self.drained),
            sink: self.sink.clone(),
        }
    }
}

impl<E: StreamEvent> EventStream<E> {
    pub fn new(sink: LuaResumeSink) -> Self {
        Self {
            queue: Arc::new(Mutex::new(Queue::default())),
            drained: Arc::new(tokio::sync::Notify::new()),
            sink,
        }
    }

    pub fn push(&self, event: E) {
        let delivery = self.lock().push(event);
        self.deliver(delivery);
    }

    /// Pipe readers can pause instead of dropping bytes while Lua is busy.
    pub async fn push_bounded(&self, event: E, limit: usize) {
        loop {
            let drained = self.drained.notified();
            {
                let mut queue = self.lock();
                if queue.closed || queue.ended {
                    return;
                }
                if queue.pending.len() < limit {
                    let delivery = queue.push(event);
                    drop(queue);
                    self.deliver(delivery);
                    return;
                }
            }
            drained.await;
        }
    }

    /// No events follow those already pushed.
    pub fn end(&self) {
        let delivery = self.lock().end();
        self.drained.notify_waiters();
        self.deliver(delivery);
    }

    /// Resolve `task_id` with the next batch, now if events are queued.
    pub fn arm(&self, task_id: u64) {
        let delivery = self.lock().arm(task_id);
        self.drained.notify_waiters();
        self.deliver(delivery);
    }

    /// Drop queued and later events; the reader sees the end.
    pub fn close(&self) {
        let delivery = self.lock().close();
        self.drained.notify_waiters();
        self.deliver(delivery);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue<E>> {
        self.queue.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn deliver(&self, delivery: Option<Delivery<E>>) {
        let Some(Delivery { task_id, batch }) = delivery else {
            return;
        };
        self.sink.resolve_with(task_id, move |lua| {
            let Some(batch) = batch else {
                return Ok(mlua::Value::Nil);
            };
            let events = crate::lua::value::new_array(lua)?;
            for (index, event) in batch.into_iter().enumerate() {
                events.raw_set(index + 1, event.into_lua(lua)?)?;
            }
            Ok(mlua::Value::Table(events))
        });
    }
}

/// Lua's end of a stream that a task feeds. Collecting it ends the task.
pub struct StreamReader {
    stream: EventStream<serde_json::Value>,
    _producer: DropGuard,
}

impl StreamReader {
    /// Reads what `produce` pushes. The stream ends when its task does.
    pub fn spawn<F>(
        sink: LuaResumeSink,
        produce: impl FnOnce(EventStream<serde_json::Value>) -> F,
    ) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let stream = EventStream::new(sink);
        let producer = CancellationToken::new();
        let (task, output) = (produce(stream.clone()), stream.clone());
        tokio::spawn(producer.clone().run_until_cancelled_owned(async move {
            task.await;
            output.end();
        }));
        Self {
            stream,
            _producer: producer.drop_guard(),
        }
    }
}

impl LuaUserData for StreamReader {
    fn add_methods<M: LuaUserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("arm", |_, this, task: u64| {
            this.stream.arm(task);
            Ok(())
        });
        methods.add_method("close", |_, this, ()| {
            this.stream.close();
            Ok(())
        });
    }
}

/// An armed task to resolve with a batch, or with nil at the end.
struct Delivery<E> {
    task_id: u64,
    batch: Option<Vec<E>>,
}

struct Queue<E> {
    pending: Vec<E>,
    armed: Option<u64>,
    ended: bool,
    closed: bool,
}

impl<E> Default for Queue<E> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            armed: None,
            ended: false,
            closed: false,
        }
    }
}

impl<E: StreamEvent> Queue<E> {
    fn push(&mut self, event: E) -> Option<Delivery<E>> {
        if self.closed || self.ended {
            return None;
        }
        let event = match self.pending.last_mut() {
            Some(last) => last.merge(event),
            None => Some(event),
        };
        self.pending.extend(event);
        self.take_armed()
    }

    fn end(&mut self) -> Option<Delivery<E>> {
        self.ended = true;
        self.take_armed()
    }

    fn arm(&mut self, task_id: u64) -> Option<Delivery<E>> {
        self.armed = Some(task_id);
        self.take_armed()
    }

    fn close(&mut self) -> Option<Delivery<E>> {
        self.closed = true;
        self.pending.clear();
        self.take_armed()
    }

    /// Resolve the armed task once there is something to tell it.
    fn take_armed(&mut self) -> Option<Delivery<E>> {
        if self.armed.is_none() || (self.pending.is_empty() && !self.ended && !self.closed) {
            return None;
        }
        let batch = (!self.pending.is_empty()).then(|| std::mem::take(&mut self.pending));
        let task_id = self.armed.take()?;
        Some(Delivery { task_id, batch })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Text(String);

    impl StreamEvent for Text {
        fn merge(&mut self, next: Self) -> Option<Self> {
            self.0.push_str(&next.0);
            None
        }

        fn into_lua(self, lua: &mlua::Lua) -> mlua::Result<mlua::Value> {
            Ok(mlua::Value::String(lua.create_string(self.0)?))
        }
    }

    fn text(s: &str) -> Text {
        Text(s.to_string())
    }

    fn batch(delivery: Option<Delivery<Text>>) -> Option<(u64, Option<Vec<Text>>)> {
        delivery.map(|d| (d.task_id, d.batch))
    }

    #[test]
    fn events_queue_until_armed_then_arrive_merged() {
        let mut queue = Queue::default();
        assert!(batch(queue.push(text("a"))).is_none());
        assert!(batch(queue.push(text("b"))).is_none());
        assert_eq!(batch(queue.arm(1)), Some((1, Some(vec![text("ab")]))));
    }

    #[test]
    fn an_armed_task_takes_the_next_event() {
        let mut queue = Queue::default();
        assert!(batch(queue.arm(1)).is_none());
        assert_eq!(
            batch(queue.push(text("a"))),
            Some((1, Some(vec![text("a")])))
        );
        assert!(batch(queue.push(text("b"))).is_none());
    }

    #[test]
    fn the_end_arrives_after_the_queued_events() {
        let mut queue = Queue::default();
        queue.push(text("a"));
        assert!(batch(queue.end()).is_none());
        assert!(batch(queue.push(text("late"))).is_none());
        assert_eq!(batch(queue.arm(1)), Some((1, Some(vec![text("a")]))));
        assert_eq!(batch(queue.arm(2)), Some((2, None)));
    }

    #[test]
    fn close_drops_events_and_ends_the_armed_task() {
        let mut queue = Queue::default();
        queue.arm(1);
        assert_eq!(batch(queue.close()), Some((1, None)));
        assert!(batch(queue.push(text("a"))).is_none());
        assert_eq!(batch(queue.arm(2)), Some((2, None)));
    }
}
