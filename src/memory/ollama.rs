//! Cliente mínimo de Ollama (`/api/chat` con salida JSON estructurada).
//!
//! Por privacidad, el historial del grupo solo se envía a un Ollama en la propia máquina: el
//! cliente se niega a usar un host que no sea de loopback salvo que se pida explícitamente.

use anyhow::{bail, Context};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "http://localhost:11434";
pub const DEFAULT_MODEL: &str = "qwen3:8b";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(900);
const NETWORK_RETRIES: u32 = 2;

#[derive(Debug, Clone)]
pub struct OllamaClient {
    http: reqwest::Client,
    base_url: String,
    model: String,
    num_ctx: u32,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    message: ChatMessage,
    #[serde(default)]
    done_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    content: String,
}

#[derive(Debug, Deserialize)]
struct TagsResponse {
    #[serde(default)]
    models: Vec<TagModel>,
}

#[derive(Debug, Deserialize)]
struct TagModel {
    name: String,
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

impl OllamaClient {
    pub fn new(
        base_url: &str,
        model: &str,
        num_ctx: u32,
        allow_remote: bool,
    ) -> anyhow::Result<Self> {
        let base_url = base_url.trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&base_url)
            .with_context(|| format!("URL de Ollama inválida: {base_url}"))?;
        let host = url.host_str().unwrap_or_default();
        if !allow_remote && !is_loopback_host(host) {
            bail!(
                "{host} no es local: el historial del chat solo se envía a un Ollama en esta \
                 máquina. Usa --allow-remote solo si de verdad quieres enviarlo fuera."
            );
        }
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("no se pudo crear el cliente HTTP")?;
        Ok(Self {
            http,
            base_url,
            model: model.to_string(),
            num_ctx,
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Comprueba que Ollama responde y que el modelo está descargado.
    pub async fn check(&self) -> anyhow::Result<()> {
        let tags: TagsResponse = self
            .http
            .get(format!("{}/api/tags", self.base_url))
            .send()
            .await
            .with_context(|| {
                format!(
                    "no se pudo conectar con Ollama en {}. ¿Está corriendo?",
                    self.base_url
                )
            })?
            .error_for_status()?
            .json()
            .await
            .context("respuesta inesperada de /api/tags")?;
        let wanted = self.model.as_str();
        let found = tags
            .models
            .iter()
            .any(|m| m.name == wanted || m.name == format!("{wanted}:latest"));
        if !found {
            bail!("el modelo {wanted} no está descargado. Ejecuta: ollama pull {wanted}");
        }
        Ok(())
    }

    /// Pide una respuesta que cumple `schema` y la devuelve como texto JSON sin interpretar.
    pub async fn chat_json(
        &self,
        system: &str,
        user: &str,
        schema: &Value,
        temperature: f32,
        max_tokens: u32,
    ) -> anyhow::Result<String> {
        let body = json!({
            "model": self.model,
            "stream": false,
            // Sin "pensar": con la salida estructurada es más rápido y no cambia el formato.
            "think": false,
            "keep_alive": "30m",
            "format": schema,
            // `num_predict` corta las generaciones descontroladas: con salida JSON un modelo pequeño
            // puede entrar en un bucle y seguir escribiendo decenas de miles de tokens.
            "options": {
                "temperature": temperature,
                "num_ctx": self.num_ctx,
                "num_predict": max_tokens,
            },
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": user },
            ],
        });

        let mut attempt = 0;
        loop {
            let result = self
                .http
                .post(format!("{}/api/chat", self.base_url))
                .json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status());
            match result {
                Ok(resp) => {
                    let parsed: ChatResponse = resp
                        .json()
                        .await
                        .context("respuesta inesperada de /api/chat")?;
                    if parsed.done_reason.as_deref() == Some("length") {
                        bail!("la respuesta se cortó al llegar al tope de {max_tokens} tokens");
                    }
                    return Ok(parsed.message.content);
                }
                Err(err) if attempt < NETWORK_RETRIES => {
                    attempt += 1;
                    tracing::warn!(attempt, error = %err, "Fallo al llamar a Ollama; reintentando");
                    tokio::time::sleep(Duration::from_secs(5 * u64::from(attempt))).await;
                }
                Err(err) => return Err(err).context("falló la llamada a Ollama"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acepta_solo_hosts_locales_por_defecto() {
        assert!(OllamaClient::new("http://localhost:11434", "m", 8192, false).is_ok());
        assert!(OllamaClient::new("http://127.0.0.1:11434/", "m", 8192, false).is_ok());
        assert!(OllamaClient::new("http://[::1]:11434", "m", 8192, false).is_ok());
    }

    #[test]
    fn rechaza_hosts_remotos_sin_permiso() {
        let err = OllamaClient::new("https://ollama.com", "m", 8192, false).unwrap_err();
        assert!(err.to_string().contains("no es local"));
        assert!(OllamaClient::new("http://192.168.1.50:11434", "m", 8192, false).is_err());
        assert!(OllamaClient::new("https://ollama.com", "m", 8192, true).is_ok());
    }

    #[test]
    fn rechaza_url_invalida() {
        assert!(OllamaClient::new("no es una url", "m", 8192, false).is_err());
    }
}
