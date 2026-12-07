# Plan: identidad de Mailo y memoria del grupo

Documento de seguimiento. Cada fase tiene casillas que se marcan en el mismo PR que la implementa.

> **El repo es público.** Este documento no contiene (ni debe contener) datos personales: nada del export del
> chat, ni IDs de usuarios, ni contenido de mensajes, ni perfiles generados.

**Leyenda:** `[tú]` lo hace el dueño del proyecto · `[yo]` lo hace Claude · `[ambos]` requiere a los dos.

## Objetivo

1. **Identidad:** el bot es **Mailo** (`@mailo_furmeets_bot`), sabe cuándo hablan de él y tiene lore: su hermano
   "tontico" es el bot de solicitudes (`@furmeets_bot`).
2. **Memoria:** cargar los últimos 6 meses del chat (export JSON de Telegram, sin media) y convertirlos en:
   - **Perfiles por miembro**, para saber de quién hablan (por nombre, apodo, `@username` o respuesta a un mensaje).
   - **Recuerdos** de eventos importantes: meets, funas, anécdotas.

## Decisiones tomadas

| Tema | Decisión |
|---|---|
| Costo | Todo gratis |
| Procesamiento del historial | **Local con Ollama** (el chat no sale del PC). Gemini gratis no sirve: Google puede usar y revisar por humanos lo que se envía |
| Memoria continua | **Resumen semanal automático** con Groq (con Zero Data Retention activado) |
| Funas y temas delicados | Se pueden usar **libremente**, como un amigo más, sin ensañarse ni revelar datos sensibles |
| Nombre "Mailo" | Responde **siempre que lo nombran**, aunque hablen de él en tercera persona |
| Hermano `@furmeets_bot` | Mailo lo conoce solo por el lore; si le hablan solo al hermano, Mailo no responde |
| Privacidad | La memoria solo se usa en el grupo autorizado (`ALLOWED_CHAT_ID`); en DMs y otros chats nunca. Si la variable no está definida, la memoria queda desactivada |

## Arquitectura

```
PC (local, privado)                         Fly.io (producción)
result.json (export, gitignored)
   -> `furry-medellin-bot import-history`
   -> Ollama (localhost)
   -> memory.json (gitignored)  --sftp-->   /data/memory.json
                                            -> `furry-medellin-bot load-memory`
                                            -> SQLite: member_profiles, memories (+FTS5)
                                            -> el bot inyecta perfiles/recuerdos al prompt
                                               (solo en el grupo autorizado)
                                            -> resumen semanal (Groq) añade recuerdos nuevos
```

`import-history` y `load-memory` son subcomandos del mismo binario (`main.rs` despacha por `std::env::args()`), así
reutilizan `db.rs` y `llm.rs`.

## Pasos previos

- [ ] `[tú]` Instalar Ollama (`winget install Ollama.Ollama`) y descargar el modelo que se acuerde (empezar con uno de ~8B; la GPU tiene 10 GB de VRAM).
- [ ] `[tú]` Telegram Desktop → grupo → Exportar historial → solo texto, formato JSON, últimos 6 meses. Guardarlo en `import/result.json` (carpeta ignorada por git).
- [ ] `[tú]` Activar **Zero Data Retention** en la consola de Groq (Data Controls).
- [ ] `[yo]` Obtener el ID del grupo desde la base de datos en Fly (`messages.chat_id`) y ponerlo como `ALLOWED_CHAT_ID` en `fly.toml`.
- [ ] `[yo]` Comprobar con `git check-ignore` que `import/`, `result.json` y `memory.json` quedan ignorados antes de cualquier commit.

## PR docs: este documento

- [x] `[yo]` Crear `docs/plan-memoria.md` y abrir su PR (solo documentación).

## PR 0: identidad de Mailo

Independiente de la memoria; se puede desplegar primero. Archivos: `src/handlers.rs`, `src/llm.rs`.

- [ ] `[yo]` Disparadores de nombre en `is_direct_interaction`: la palabra `mailo` (también `mailito`) y la frase `bot del grupo`, sobre texto normalizado (minúsculas, sin tildes) y por palabra completa.
- [ ] `[yo]` Regla del hermano: si el mensaje trae `@furmeets_bot` o "bot de solicitudes" y ningún disparador de Mailo, no se activa; si aparecen ambos, sí.
- [ ] `[yo]` Ajustar el prompt directo: de "te habló directamente" a "te nombraron o te hablaron".
- [ ] `[ambos]` Escribir el lore en `SYSTEM_PROMPT` (borrador abajo); `[tú]` lo revisas y ajustas antes de mergear.
- [ ] `[yo]` Tests: `mailo`, `Mailo,`, `oye MAILO`, "bot del grupo"; no activarse con subcadenas (por ejemplo "mailorca"); el hermano solo y ambos juntos; `@mailo_furmeets_bot` y las respuestas siguen funcionando como hoy.
- [ ] `[yo]` `cargo fmt`, `clippy -D warnings`, `cargo test` en verde y despliegue por CI.
- [ ] `[tú]` Probar en el grupo: "Mailo, quién eres", "el bot del grupo es raro", y mencionar solo a `@furmeets_bot`.

**Borrador del lore:**

- Te llamas Mailo (`@mailo_furmeets_bot`), el bot del grupo de la comunidad Furry de Medellín. Si preguntan quién eres o qué haces, te presentas con naturalidad y mencionas tus comandos.
- Cuando hablan de "el bot del grupo" o de "Mailo", hablan de ti: respondes en primera persona.
- `@furmeets_bot` es el bot de solicitudes y es tu hermano tontico: lo molestas con cariño y humor, sin ser cruel; él hace lo suyo y tú lo tuyo.
- Mantienes el estilo definido (minúsculas, sin tildes, poca puntuación, espanglish ocasional, emoticones moderados).
- No inventas capacidades que no tienes ni cosas que haya hecho tu hermano.

## PR A: esquema y uso de la memoria en runtime

No cambia el comportamiento hasta que haya datos cargados. Archivos: `src/db.rs`, `src/handlers.rs`, `src/llm.rs`, `fly.toml`.

- [ ] `[yo]` Tablas en `init_schema`: `member_profiles`, `memories`, `memories_fts` (FTS5; ya habilitado en el SQLite empaquetado) y `meta`.
- [ ] `[yo]` Funciones en `db.rs` (mismo estilo que `upsert_fursona`): upsert y lookup de perfiles, inserción/reemplazo de recuerdos por `source`, búsqueda FTS, get/set de `meta`.
- [ ] `[yo]` `AppState.allowed_chat_id` desde `ALLOWED_CHAT_ID`; sin valor, la memoria queda desactivada.
- [ ] `[yo]` `build_memory_context`: perfil del autor, hasta 3 perfiles mencionados (alias, `@username` vía `fursonas`, autor del mensaje respondido) y hasta 4 recuerdos por FTS5; presupuesto de ~700 tokens.
- [ ] `[yo]` Inyectar el contexto en los prompts de respuesta directa y espontánea, solo en el grupo autorizado.
- [ ] `[yo]` Reglas de memoria en `SYSTEM_PROMPT`: usarla con naturalidad, no recitarla, no inventar más allá de ella.
- [ ] `[yo]` Tests: FTS5, detección de menciones y alias, gate por chat (DMs y otros chats nunca reciben memoria).
- [ ] `[yo]` CI en verde y despliegue.

## PR B: importador local y carga a producción

Archivos: nuevo módulo `src/memory/`, `src/main.rs`, `Cargo.toml` (`regex`), `.gitignore`, `deploy/README.md`.

- [ ] `[yo]` Parseo en streaming de `result.json` (sin cargar 400 MB en memoria); solo mensajes de usuarios con texto (el campo `text` puede ser string o lista de fragmentos).
- [ ] `[yo]` Limpieza de privacidad antes de cualquier LLM: teléfonos, emails y URLs.
- [ ] `[yo]` Tabla de hablantes (`from_id` → user_id con sus alias) y exclusión de bots (Mailo, `@furmeets_bot`) con `--exclude-name`.
- [ ] `[yo]` Compactar repeticiones reutilizando `compact_messages` y trocear por huecos de tiempo (> 3 h) o ~5-6k tokens.
- [ ] `[yo]` Cliente de Ollama con salida JSON estructurada; extracción por tramo (`events` y `facts`); 1 reintento si el JSON es inválido; progreso reanudable en un `.jsonl` local.
- [ ] `[yo]` Reducción: deduplicar y fusionar recuerdos (objetivo ~100-200 con importancia ≥ 3), generar un perfil de ≤ 120 palabras con apodos por cada miembro con mensajes suficientes, y resolver nombres a `user_id`.
- [ ] `[yo]` Salida `memory.json` y subcomando `load-memory` (reemplaza las filas `source='import'` y borra el archivo).
- [ ] `[yo]` `.gitignore` con `import/`, `result.json`, `memory.json` y los archivos de progreso; documentar el flujo en `deploy/README.md`.
- [ ] `[tú]` Importar primero un trozo pequeño (~2.000 mensajes) y revisar a mano el resultado: ¿es correcto y no inventa nada?
- [ ] `[tú]` Si el piloto es bueno, importar el historial completo.
- [ ] `[ambos]` Subir con `flyctl ssh sftp` a `/data/memory.json` y ejecutar `flyctl ssh console -C "furry-medellin-bot load-memory /data/memory.json"`; comprobar el conteo de filas.
- [ ] `[tú]` Probar en el grupo: preguntar por un miembro por nombre, apodo y `@username`; y en un chat privado con el bot la misma pregunta **no** debe usar memoria.

## PR C: resumen semanal automático

Archivos: `src/main.rs`, `src/llm.rs`, `src/db.rs`.

- [ ] `[yo]` Tarea `tokio::spawn` (mismo patrón que la limpieza): cada 6 h revisa `meta.last_digest_ts` y, si pasaron ≥ 7 días, resume los mensajes del grupo autorizado desde esa marca.
- [ ] `[yo]` Subir `CLEANUP_DAYS` de 7 a 14 para que la ventana semanal nunca pierda mensajes.
- [ ] `[yo]` `LlmRoute::GroqOnly`: esta tarea nunca debe caer a Gemini gratis. Tramos de ~4k tokens con pausas (límite gratis de Groq: 8K tokens/min y 200K/día).
- [ ] `[yo]` Insertar recuerdos `source='weekly'` y actualizar perfiles con hechos nuevos.
- [ ] `[tú]` Confirmar que Zero Data Retention está activo en Groq antes del primer resumen.
- [ ] `[ambos]` Forzar una ejecución (ajustando `last_digest_ts`) y revisar los recuerdos nuevos.

## Opcional: control para cada miembro

Requiere visto bueno antes de implementarse.

- [ ] `[yo]` `/perfil`: solo en privado, muestra el perfil de quien lo pide.
- [ ] `[yo]` `/olvidame`: borra el perfil de quien lo pide y lo excluye de futuros resúmenes.

## Privacidad: resumen de medidas

- El historial se procesa solo en local; Ollama escucha solo en localhost.
- El repo es público: nada del export, de `memory.json` ni de los archivos de progreso se commitea.
- La memoria vive solo en el volumen cifrado de Fly y se usa solo en el grupo autorizado.
- El código no registra el texto de los mensajes en los logs.
- Pendiente a considerar: el bot ya envía los últimos mensajes a Groq/Gemini al responder, y `/resumen` manda hasta 1000 mensajes a Gemini gratis. Conviene activar Zero Data Retention en Groq y valorar mover `/resumen`.

## Verificación final

- [ ] `cargo fmt`, `cargo clippy --all-targets -- -D warnings` y `cargo test` pasan en cada PR.
- [ ] `git status` y `git check-ignore` confirman que ningún export ni `memory.json` entra al repo.
- [ ] Los logs de Fly no muestran texto de mensajes.
- [ ] Identidad: "Mailo, quién eres" y "el bot del grupo es raro" responden en primera persona; mencionar solo a `@furmeets_bot` no activa a Mailo.
- [ ] Memoria: en el grupo usa perfiles y recuerdos; en un chat privado no.
