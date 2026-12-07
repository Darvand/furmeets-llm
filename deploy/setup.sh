#!/usr/bin/env bash
# Prepara una VM Ubuntu 24.04 (Oracle Always Free) para correr el bot.
# Es idempotente: se puede ejecutar varias veces sin romper nada.
#
# Uso (en la VM):  sudo bash setup.sh
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
  echo "Ejecuta este script con sudo." >&2
  exit 1
fi

APP_DIR=/opt/furry-bot
STATE_DIR=/var/lib/furry-bot
BACKUP_DIR=/var/backups/furry-bot
ENV_FILE=/etc/furry-bot.env

echo "==> Instalando dependencias"
apt-get update -y
apt-get install -y ca-certificates sqlite3
# libssl3 se llama libssl3t64 en Ubuntu 24.04
apt-get install -y libssl3t64 || apt-get install -y libssl3

echo "==> Creando usuario de servicio y directorios"
if ! id furrybot >/dev/null 2>&1; then
  useradd --system --home-dir "$STATE_DIR" --shell /usr/sbin/nologin furrybot
fi
install -d -m 0755 -o root -g root "$APP_DIR"
install -d -m 0750 -o furrybot -g furrybot "$STATE_DIR"
install -d -m 0750 -o root -g root "$BACKUP_DIR"

echo "==> Archivo de configuracion $ENV_FILE"
if [[ ! -f "$ENV_FILE" ]]; then
  cat > "$ENV_FILE" <<'EOF'
# Variables de entorno del bot. Rellena los valores y guarda.
TELOXIDE_TOKEN=
GROQ_API_KEY=
GEMINI_API_KEY=

DATABASE_URL=sqlite:/var/lib/furry-bot/furry_medellin.db?mode=rwc

# Opcionales (descomenta para cambiar los valores por defecto)
#GROQ_MODEL=openai/gpt-oss-120b
#GEMINI_MODEL=gemini-3.5-flash-lite
#SPONTANEOUS_EVERY_N_MESSAGES=90
#COOLDOWN_SECONDS=15
RUST_LOG=info
EOF
  chmod 600 "$ENV_FILE"
  chown root:root "$ENV_FILE"
  echo "   Creado. EDITALO antes del primer despliegue: sudo nano $ENV_FILE"
else
  echo "   Ya existe, no se toca."
fi

echo "==> Servicio systemd"
cat > /etc/systemd/system/furry-bot.service <<'EOF'
[Unit]
Description=Bot de Telegram Furry Medellin
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=furrybot
Group=furrybot
WorkingDirectory=/var/lib/furry-bot
EnvironmentFile=/etc/furry-bot.env
ExecStart=/opt/furry-bot/furry-medellin-bot
Restart=always
RestartSec=10

# Endurecimiento
NoNewPrivileges=true
PrivateTmp=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/lib/furry-bot

[Install]
WantedBy=multi-user.target
EOF

echo "==> Backup diario de SQLite (7 dias)"
cat > /usr/local/bin/furry-bot-backup <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
DB=/var/lib/furry-bot/furry_medellin.db
OUT=/var/backups/furry-bot
[[ -f "$DB" ]] || exit 0
sqlite3 "$DB" ".backup '$OUT/furry_medellin-$(date +%F).db'"
find "$OUT" -name 'furry_medellin-*.db' -mtime +7 -delete
EOF
chmod 0755 /usr/local/bin/furry-bot-backup

cat > /etc/systemd/system/furry-bot-backup.service <<'EOF'
[Unit]
Description=Backup de la base de datos del bot

[Service]
Type=oneshot
ExecStart=/usr/local/bin/furry-bot-backup
EOF

cat > /etc/systemd/system/furry-bot-backup.timer <<'EOF'
[Unit]
Description=Backup diario de la base de datos del bot

[Timer]
OnCalendar=*-*-* 04:00:00
Persistent=true

[Install]
WantedBy=timers.target
EOF

systemctl daemon-reload
systemctl enable furry-bot.service
systemctl enable --now furry-bot-backup.timer

echo
echo "Listo. Siguientes pasos:"
echo "  1. sudo nano $ENV_FILE   (pon el token y las API keys)"
echo "  2. Haz un push a main (o lanza el workflow) para que el CI suba el binario y arranque el servicio."
echo "  Logs:    sudo journalctl -u furry-bot -f"
echo "  Estado:  systemctl status furry-bot"
