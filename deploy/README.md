# Despliegue en Oracle Cloud (Always Free)

El bot corre como servicio `systemd` en una VM Ubuntu 24.04. El CI compila el binario
y lo sube por SSH en cada push a `main`.

## Una sola vez: preparar la VM

1. Crea la VM (Ubuntu 24.04, forma `VM.Standard.A1.Flex` o `VM.Standard.E2.1.Micro`, IP pública)
   con la llave pública de despliegue.
2. Entra por SSH y ejecuta el script de preparación:

   ```bash
   curl -fsSL https://raw.githubusercontent.com/Darvand/furmeets-llm/main/deploy/setup.sh -o setup.sh
   less setup.sh        # revísalo antes de ejecutarlo
   sudo bash setup.sh
   ```

3. Rellena las claves del bot (nunca van al repo ni a GitHub):

   ```bash
   sudo nano /etc/furry-bot.env
   ```

## Secretos y variables del repositorio (GitHub > Settings > Secrets and variables > Actions)

| Nombre | Tipo | Valor |
|---|---|---|
| `DEPLOY_HOST` | secret | IP pública de la VM |
| `DEPLOY_USER` | secret | usuario SSH (`ubuntu`) |
| `DEPLOY_SSH_KEY` | secret | llave privada de despliegue |
| `DEPLOY_KNOWN_HOSTS` | secret | salida de `ssh-keyscan -t ed25519 <IP>` |
| `DEPLOY_ENABLED` | variable | `true` para activar el despliegue |

## Operación

```bash
systemctl status furry-bot          # estado
sudo journalctl -u furry-bot -f     # logs en vivo
ls /var/backups/furry-bot           # backups diarios de SQLite (7 días)
```

Solo debe haber una instancia del bot con el mismo token: apaga el bot local al activar el del servidor.
