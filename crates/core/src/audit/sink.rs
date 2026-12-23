//! Sink contract. Every sink is fail-open: `write` returns `Err` and the
//! caller counts a drop; nothing here may block a tool call.

pub trait AuditSink: Send + Sync {
    fn name(&self) -> &'static str;
    fn write(&self, line: &str) -> Result<(), String>;
    /// Write and confirm the record has left the process (a required
    /// `tool_intent`). A buffering sink must deliver before resolving.
    fn write_now(&self, line: &str) -> futures::future::BoxFuture<'static, Result<(), String>> {
        Box::pin(std::future::ready(self.write(line)))
    }
    /// Push any buffered records now (process exit, session end).
    fn flush(&self) {}
    /// Records lost inside the sink after `write` accepted them (e.g. a
    /// failed batch POST). Added to the registry's write-failure count.
    fn dropped_extra(&self) -> u64 {
        0
    }
}
