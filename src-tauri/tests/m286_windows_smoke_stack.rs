// SPDX-License-Identifier: Apache-2.0
use std::fs;

#[test]
fn responses_transport_future_is_boxed_off_the_windows_worker_stack() {
    let source = fs::read_to_string("src/agent/model_transport.rs")
        .expect("read model transport source");
    assert!(source.contains("Box::pin(self.call_openai_responses_model("));
    assert!(source.contains("Box::pin(\n                    self.call_openai_transport("));
    assert!(source.contains("Box::pin(transport.complete(messages, tools, opts))"));
    assert!(source.contains("0xc00000fd"));

    let adapter = fs::read_to_string("src/agent/mod.rs").expect("read desktop agent adapter");
    assert!(adapter.contains("Box::pin(codefactory_agent_loop::run::run_agent_loop("));
    assert!(adapter.contains("1 MiB main"));
}
