use kurouter_plugin::{Context, Plugin, Result, Value, json, run};

struct Echo;

impl Plugin for Echo {
    fn id(&self) -> &str {
        "rust-echo"
    }

    fn models(&self, _: &Context) -> Result<Vec<String>> {
        Ok(vec!["rust-echo".into()])
    }

    fn execute(&self, ctx: &Context) -> Result<Value> {
        let text = &ctx.payload["messages"][0]["content"];
        Ok(
            json!({"id":"echo","object":"chat.completion","created":0,"model":ctx.model(),
            "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}]}),
        )
    }

    fn stream(&self, ctx: &Context) -> Result<()> {
        let text = &ctx.payload["messages"][0]["content"];
        for (delta, reason) in [
            (json!({"role":"assistant","content":text}), Value::Null),
            (json!({}), json!("stop")),
        ] {
            ctx.emit(&json!({"id":"echo","object":"chat.completion.chunk","created":0,"model":ctx.model(),
                 "choices":[{"index":0,"delta":delta,"finish_reason":reason}]}))?;
        }
        Ok(())
    }
}

fn main() -> std::io::Result<()> {
    run(Echo)
}
