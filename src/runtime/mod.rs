use crate::mcp::Call;

pub enum Event {
    Tool(Call),
    Warning(String),
}
