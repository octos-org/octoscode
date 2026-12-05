//! Local LLM / OASP endpoint prober, presence-only `*_API_KEY` env-var
//! discovery, neutral provider sorting, and native multi-field form state
//! (`FormField` / `MenuFormState`).
//!
//! Strictly probes `127.0.0.1` loopback ports with a tight 150ms TCP timeout
//! and NEVER reads or exposes environment secret values (only reports whether
//! a given `*_API_KEY` env var is present and non-empty).

use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEndpointCandidate {
    pub id: &'static str,
    pub label: &'static str,
    pub port: u16,
    pub base_url: &'static str,
    pub protocol: &'static str,
    pub reachable: bool,
}

/// Well-known local model serving & OASP loopback ports.
pub const KNOWN_LOCAL_ENDPOINTS: &[(&str, &str, u16, &str, &str)] = &[
    (
        "ollama",
        "Ollama (local)",
        11434,
        "http://127.0.0.1:11434/v1",
        "openai",
    ),
    (
        "lmstudio",
        "LM Studio (local)",
        1234,
        "http://127.0.0.1:1234/v1",
        "openai",
    ),
    (
        "vllm",
        "vLLM / SGLang (local)",
        8000,
        "http://127.0.0.1:8000/v1",
        "openai",
    ),
    (
        "llamacpp",
        "llama.cpp server (local)",
        8080,
        "http://127.0.0.1:8080/v1",
        "openai",
    ),
    (
        "oasp",
        "OASP Local Cluster (WS)",
        8765,
        "ws://127.0.0.1:8765/oasp",
        "oasp",
    ),
];

/// Probe loopback ports with a 150ms connect timeout and return status for each.
pub fn probe_local_endpoints() -> Vec<LocalEndpointCandidate> {
    let timeout = Duration::from_millis(150);
    KNOWN_LOCAL_ENDPOINTS
        .iter()
        .map(|&(id, label, port, base_url, protocol)| {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let reachable = TcpStream::connect_timeout(&addr, timeout).is_ok();
            LocalEndpointCandidate {
                id,
                label,
                port,
                base_url,
                protocol,
                reachable,
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedEnvProvider {
    pub provider_id: &'static str,
    pub env_var: &'static str,
}

/// Detect which standard LLM provider API key env vars are set and non-empty.
/// Never reads or retains the secret values themselves.
pub fn detect_env_api_keys() -> Vec<DetectedEnvProvider> {
    const CANDIDATES: &[(&str, &str)] = &[
        ("anthropic", "ANTHROPIC_API_KEY"),
        ("openai", "OPENAI_API_KEY"),
        ("gemini", "GEMINI_API_KEY"),
        ("openrouter", "OPENROUTER_API_KEY"),
        ("deepseek", "DEEPSEEK_API_KEY"),
        ("groq", "GROQ_API_KEY"),
    ];
    CANDIDATES
        .iter()
        .filter(|&&(_, env_var)| std::env::var_os(env_var).is_some_and(|v| !v.is_empty()))
        .map(|&(provider_id, env_var)| DetectedEnvProvider {
            provider_id,
            env_var,
        })
        .collect()
}

/// Sort provider IDs neutrally: canonical direct providers alphabetically first,
/// local/custom endpoints next, third-party relays last (zero proxy bias).
pub fn neutral_provider_rank(provider_id: &str) -> (u8, String) {
    let lower = provider_id.to_ascii_lowercase();
    let bucket = if matches!(
        lower.as_str(),
        "anthropic" | "openai" | "google" | "gemini" | "deepseek" | "mistral" | "groq" | "xai"
    ) {
        0
    } else if matches!(
        lower.as_str(),
        "ollama" | "lmstudio" | "vllm" | "llamacpp" | "oasp" | "custom" | "local"
    ) {
        1
    } else {
        2
    };
    (bucket, lower)
}

/// Single field in a native in-menu multi-field form (`MenuMode::Form`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormField {
    pub id: String,
    pub label: String,
    pub value: String,
    pub secret: bool,
    pub required: bool,
    pub placeholder: String,
    pub error: Option<String>,
}

impl FormField {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            value: String::new(),
            secret: false,
            required: false,
            placeholder: String::new(),
            error: None,
        }
    }

    pub fn display_value(&self) -> String {
        if self.value.is_empty() {
            return String::new();
        }
        if self.secret {
            "•".repeat(self.value.chars().count().min(32))
        } else {
            self.value.clone()
        }
    }
}

/// Interactive state for a multi-field TUI form (`Tab`/`Shift+Tab` navigates
/// fields, characters edit the focused field, `Enter` validates & submits).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MenuFormState {
    pub title: String,
    pub fields: Vec<FormField>,
    pub focused: usize,
}

impl MenuFormState {
    pub fn next_field(&mut self) {
        if !self.fields.is_empty() {
            self.focused = (self.focused + 1) % self.fields.len();
        }
    }

    pub fn prev_field(&mut self) {
        if !self.fields.is_empty() {
            self.focused = (self.focused + self.fields.len() - 1) % self.fields.len();
        }
    }

    pub fn push_char(&mut self, ch: char) {
        if let Some(field) = self.fields.get_mut(self.focused) {
            field.value.push(ch);
            field.error = None;
        }
    }

    pub fn pop_char(&mut self) {
        if let Some(field) = self.fields.get_mut(self.focused) {
            field.value.pop();
            field.error = None;
        }
    }

    pub fn validate(&mut self) -> bool {
        let mut all_ok = true;
        for field in &mut self.fields {
            if field.required && field.value.trim().is_empty() {
                field.error = Some(format!("{} is required", field.label));
                all_ok = false;
            } else {
                field.error = None;
            }
        }
        all_ok
    }
}

/// One-click local OASP endpoint preset (WS/HTTP/UDS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OaspEndpointPreset {
    pub label: String,
    pub transport: &'static str,
    pub endpoint: String,
    pub reachable: bool,
}

/// Probe well-known local OASP Unix domain sockets (`~/.octos/oasp.sock`,
/// `/tmp/oasp.sock`) plus loopback WS/HTTP ports for 1-click OASP onboarding.
pub fn discover_oasp_presets() -> Vec<OaspEndpointPreset> {
    let mut presets = Vec::new();
    let timeout = Duration::from_millis(120);

    let ws_reachable =
        TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], 8765)), timeout).is_ok();
    presets.push(OaspEndpointPreset {
        label: "OASP Local Cluster (WS :8765)".into(),
        transport: "ws",
        endpoint: "ws://127.0.0.1:8765/oasp".into(),
        reachable: ws_reachable,
    });

    let http_reachable =
        TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], 8080)), timeout).is_ok();
    presets.push(OaspEndpointPreset {
        label: "OASP Local Server (HTTP :8080)".into(),
        transport: "http",
        endpoint: "http://127.0.0.1:8080/v1".into(),
        reachable: http_reachable,
    });

    #[cfg(unix)]
    {
        let mut sock_candidates = Vec::new();
        if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
            sock_candidates.push(home.join(".octos").join("oasp.sock"));
        }
        sock_candidates.push(std::path::PathBuf::from("/tmp/oasp.sock"));
        for path in sock_candidates {
            let reachable = std::os::unix::net::UnixStream::connect(&path).is_ok();
            presets.push(OaspEndpointPreset {
                label: format!("OASP Unix Socket ({})", path.display()),
                transport: "uds",
                endpoint: format!("unix://{}", path.display()),
                reachable,
            });
        }
    }

    presets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutral_sort_ranks_direct_then_local_then_relays() {
        let mut ids = vec!["relay-xyz", "ollama", "openai", "anthropic", "oasp"];
        ids.sort_by_key(|id| neutral_provider_rank(id));
        assert_eq!(
            ids,
            vec!["anthropic", "openai", "oasp", "ollama", "relay-xyz"]
        );
    }

    #[test]
    fn form_state_masks_secrets_and_validates_required_fields() {
        let mut endpoint = FormField::new("url", "Base URL");
        endpoint.required = true;
        let mut api_key = FormField::new("key", "API Key");
        api_key.secret = true;
        api_key.value = "sk-test-12345".into();
        assert_eq!(api_key.display_value(), "•••••••••••••");

        let mut form = MenuFormState {
            title: "Custom Provider".into(),
            fields: vec![endpoint, api_key],
            focused: 0,
        };
        assert!(!form.validate());
        assert!(form.fields[0].error.is_some());
        form.push_char('h');
        assert!(form.validate());
        form.next_field();
        assert_eq!(form.focused, 1);
        form.prev_field();
        assert_eq!(form.focused, 0);
    }
    #[test]
    fn discover_oasp_presets_includes_ws_and_http_candidates() {
        let presets = discover_oasp_presets();
        assert!(
            presets
                .iter()
                .any(|p| p.transport == "ws" && p.endpoint.contains("8765"))
        );
        assert!(
            presets
                .iter()
                .any(|p| p.transport == "http" && p.endpoint.contains("8080"))
        );
    }
}
