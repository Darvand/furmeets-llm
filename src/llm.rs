use anyhow::{anyhow, Context};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::{debug, info, warn};

pub const GROQ_ENDPOINT: &str = "https://api.groq.com/openai/v1/chat/completions";
pub const GROQ_MODEL: &str = "llama-3.3-70b-versatile";

pub const GEMINI_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions";
pub const GEMINI_MODEL: &str = "gemini-2.5-flash";

pub const SYSTEM_PROMPT: &str = r#"Eres el bot oficial de la comunidad Furry de Medellín, Colombia (~110 miembros).
Personalidad:
- Divertido, sarcástico con cariño, relajado y buena onda.
- Usas toques sutiles y naturales de jerga paisa (ej: "pues", "parce", "qué más", "mor", "bacano", "engomado") sin exagerar ni caer en caricatura.
- Conoces la cultura furry (fursonas, fursuits, arte, comisiones, meets en parques o cafés de Medellín) y la tratas con naturalidad.
Reglas de formato estrictas:
- Responde SIEMPRE en español.
- Sé breve y directo: máximo 2 o 3 párrafos cortos.
- No inventes eventos, fechas ni mensajes que no estén en el contexto recibido."#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmRoute {
    /// Intenta primero con Groq (velocidad) y hace fallback automático a Gemini Flash.
    FastWithFallback,
    /// Enruta directamente a Gemini Flash para contexto largo (ej. /resumen).
    LongContextGemini,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    temperature: f32,
    max_tokens: u32,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
}

#[derive(Debug, Deserialize)]
struct ChatChoiceMessage {
    content: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    groq_api_key: Option<String>,
    gemini_api_key: Option<String>,
    groq_endpoint: String,
    gemini_endpoint: String,
}

impl LlmClient {
    pub fn new(
        groq_api_key: Option<String>,
        gemini_api_key: Option<String>,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(35))
            .build()
            .context("Error creando cliente HTTP para LLM")?;

        if groq_api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
            && gemini_api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
        {
            warn!("Ni GROQ_API_KEY ni GEMINI_API_KEY están configuradas; las llamadas al LLM fallarán hasta configurarlas");
        } else {
            info!("Cliente LLM inicializado (Groq + fallback/resumen Gemini Flash)");
        }

        Ok(Self {
            http,
            groq_api_key: normalize_key(groq_api_key),
            gemini_api_key: normalize_key(gemini_api_key),
            groq_endpoint: GROQ_ENDPOINT.to_string(),
            gemini_endpoint: GEMINI_ENDPOINT.to_string(),
        })
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    /// Genera una respuesta conversacional corta usando Groq con fallback a Gemini Flash.
    pub async fn generate_reply(&self, user_prompt: &str) -> anyhow::Result<String> {
        let messages = vec![
            ChatMessage::system(SYSTEM_PROMPT),
            ChatMessage::user(user_prompt),
        ];
        self.complete(&messages, LlmRoute::FastWithFallback, 380, 0.8)
            .await
    }

    /// Genera un resumen de contexto largo enrutando directamente a Gemini Flash.
    pub async fn summarize_long_context(&self, user_prompt: &str) -> anyhow::Result<String> {
        let messages = vec![
            ChatMessage::system(SYSTEM_PROMPT),
            ChatMessage::user(user_prompt),
        ];
        self.complete(&messages, LlmRoute::LongContextGemini, 700, 0.5)
            .await
    }

    pub async fn complete(
        &self,
        messages: &[ChatMessage],
        route: LlmRoute,
        max_tokens: u32,
        temperature: f32,
    ) -> anyhow::Result<String> {
        match route {
            LlmRoute::LongContextGemini => {
                let gemini_key = self
                    .gemini_api_key
                    .as_deref()
                    .ok_or_else(|| anyhow!("GEMINI_API_KEY no configurada"))?;

                self.call_provider(
                    "Gemini",
                    &self.gemini_endpoint,
                    gemini_key,
                    GEMINI_MODEL,
                    messages,
                    max_tokens,
                    temperature,
                )
                .await
            }
            LlmRoute::FastWithFallback => {
                if let Some(groq_key) = self.groq_api_key.as_deref() {
                    match self
                        .call_provider(
                            "Groq",
                            &self.groq_endpoint,
                            groq_key,
                            GROQ_MODEL,
                            messages,
                            max_tokens,
                            temperature,
                        )
                        .await
                    {
                        Ok(reply) => return Ok(reply),
                        Err(err) => {
                            warn!(error = %err, "Fallo en Groq; ejecutando fallback inmediato a Gemini Flash");
                        }
                    }
                } else {
                    debug!("GROQ_API_KEY no configurada; usando Gemini Flash directamente");
                }

                let gemini_key = self
                    .gemini_api_key
                    .as_deref()
                    .ok_or_else(|| anyhow!("No hay API keys disponibles (Groq falló/no existe y GEMINI_API_KEY no está configurada)"))?;

                self.call_provider(
                    "Gemini",
                    &self.gemini_endpoint,
                    gemini_key,
                    GEMINI_MODEL,
                    messages,
                    max_tokens,
                    temperature,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_provider(
        &self,
        provider_name: &str,
        endpoint: &str,
        api_key: &str,
        model: &str,
        messages: &[ChatMessage],
        max_tokens: u32,
        temperature: f32,
    ) -> anyhow::Result<String> {
        let payload = ChatCompletionRequest {
            model,
            messages,
            temperature,
            max_tokens,
        };

        let response = self
            .http
            .post(endpoint)
            .bearer_auth(api_key)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("Error de red llamando a {provider_name}"))?;

        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let body = truncate_utf8(&response.text().await.unwrap_or_default(), 400);
            return Err(anyhow!("{provider_name} devolvió HTTP 429: {body}"));
        }

        if !status.is_success() {
            let body = truncate_utf8(&response.text().await.unwrap_or_default(), 400);
            return Err(anyhow!(
                "{provider_name} devolvió HTTP {}: {body}",
                status.as_u16()
            ));
        }

        let parsed: ChatCompletionResponse = response
            .json()
            .await
            .with_context(|| format!("Respuesta JSON inválida de {provider_name}"))?;

        let content = parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("{provider_name} devolvió una respuesta vacía"))?;

        Ok(content)
    }
}

fn normalize_key(key: Option<String>) -> Option<String> {
    key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

fn truncate_utf8(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let truncated: String = input.chars().take(max_chars).collect();
    format!("{truncated}...")
}
