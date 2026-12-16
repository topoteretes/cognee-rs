#![allow(
    dead_code,
    reason = "test support module — every consumer uses a different subset"
)]
//! A scripted extraction LLM shared by the delete tests (`type_delete`,
//! `shared_store_edge_delete`): the graph it returns is spelled out in the
//! document text itself, so a test states exactly which entities, types and
//! edges each document produces.

use cognee_llm::{LlmResult, Message, MessageRole};
use serde_json::{Value, json};

/// Answers each chunk from its text: one node per `Name:Type` token (type
/// `Untyped` is the empty type), and one edge per `Source~relationship~Target`
/// token, so an entity's only edges are its chunk's `contains`, its `is_a`
/// edges and the edges named that way.
pub struct TypesLlm;

pub fn graph_from(text: &str) -> Value {
    let edges: Vec<Value> = text
        .split_whitespace()
        .filter_map(|token| {
            let mut parts = token.split('~');
            let (source, relationship, target) = (parts.next()?, parts.next()?, parts.next()?);
            Some(json!({"source_node_id": source.to_lowercase(),
                        "target_node_id": target.to_lowercase(),
                        "relationship_name": relationship}))
        })
        .collect();
    let nodes: Vec<Value> = text
        .split_whitespace()
        .filter_map(|token| token.split_once(':'))
        .filter(|(name, kind)| {
            [name, kind].iter().all(|part| {
                part.chars().next().is_some_and(char::is_uppercase)
                    && part.chars().all(char::is_alphabetic)
            })
        })
        .map(|(name, kind)| {
            let kind = if kind == "Untyped" { "" } else { kind };
            json!({"id": name.to_lowercase(), "name": name, "type": kind,
                   "description": format!("{name} as a {kind}.")})
        })
        .collect();
    json!({"nodes": nodes, "edges": edges})
}

#[async_trait::async_trait]
impl cognee_llm::Llm for TypesLlm {
    async fn generate(
        &self,
        _messages: Vec<Message>,
        _options: Option<cognee_llm::GenerationOptions>,
    ) -> LlmResult<cognee_llm::GenerationResponse> {
        unreachable!("the cognify pipeline only uses structured output")
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        messages: Vec<Message>,
        _json_schema: &Value,
        _options: Option<cognee_llm::GenerationOptions>,
    ) -> LlmResult<Value> {
        let text: String = messages
            .iter()
            .filter(|message| message.role == MessageRole::User)
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        Ok(graph_from(&text))
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("mock-types")
    }
}
