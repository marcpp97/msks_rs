# msks-rs frente a Docker Sandboxes (`sbx`)

Fuente de `sbx`: su documentación (`docs.docker.com/reference/cli/sbx/`, páginas de
arquitectura y plantillas), leída en diciembre de 2026. Estado: **hecho** (probado
con tests), **parcial**, **diferido**, **fuera** (no aplica a un producto local y
abierto; con el motivo). «Probado» = con tests automáticos que corren aquí (sin
KVM); lo que exige KVM o Docker lo lanza el coordinador (ver `PLAN-RUST.md`).

## Verbos de `sbx` y su equivalente

| `sbx` | msks-rs | Estado |
|---|---|---|
| `run <agente>` (claude, codex, gemini, opencode, copilot, shell…) | `msks run <agente> [ruta]`: crea o reutiliza el workspace `<agente>-<dir>`, monta la ruta en el mismo camino, arranca y abre el agente por ssh | hecho (lógica probada; el arranque real, no) |
| `create` | `msks create` (`--image --cpus --mem-mib --share --ssh-key …`) | hecho |
| `ls` / `inspect` | `msks ls` (`list`) / `msks info` (`inspect`) (tabla; `--json` global) | hecho |
| `stop` / `rm` / `prune` | `msks stop` / `rm` / `prune [--dry-run] [-f]` | hecho |
| `reset` (borra todo) | `msks reset <ws>` devuelve un workspace a su imagen; para todo: `msks prune` + `rm` | parcial |
| `exec -it -u -w -e --env-file` | `msks exec` (sobre ssh, con las mismas opciones) y `msks ssh` | hecho |
| `cp` | `msks cp ./f ws:/dst` / `ws:/f ./` (tar propio por el agente, `-L`) | hecho |
| `port publish/unpublish/ls` | `msks port add/rm/ls` (= `msks proxy …`) (`-L` host→guest, `-R`), `msks forward` | hecho (otro nombre) |
| `df` | `msks df` (= `storage`) | hecho |
| `diagnose` | `msks doctor` (tabla de comprobaciones y qué instalar; avisa si `/dev/kvm` existe pero la cuenta no puede abrirlo) | hecho; sin paquete de diagnóstico para subir |
| `policy allow/deny/ls/rm/check/log/reset` | `msks policy …` (reglas HTTP `[MÉTODO ]host[/ruta][?query]`, por workspace o globales, en caliente, persistentes en `policy.json`) | hecho |
| `policy approval` (aprobar peticiones) | `msks egress ls/decide/watch` (modo `interactive`), consola de decisión en TUI/GUI | hecho |
| `policy init` / `refresh` | `MSKSD_EGRESS_*`; `kill -HUP msksd` recarga las reglas de entorno | hecho |
| Política de red por dominio (allow/deny de hosts) | modos de egress por workspace (`allow`, `static`, `interactive`) + lista blanca + reglas HTTP | hecho |
| Inyección de credenciales por proxy (el agente solo ve un valor ficticio) | `msks secret mint/ls/revoke/renew/unlock/audit/probe`; centinelas `mskssec1_…`; cifrado age; el valor real nunca entra en el guest | hecho |
| `secret set/ls/rm/import` | `msks secret set <servicio>`, `ls`, `rm` (= `revoke`), `mint` | hecho: anthropic, openai, github, google (valor por `-t`, variable del host o stdin) |
| Credenciales de proveedores LLM | proxy LLM propio (Anthropic y compatibles OpenAI, traduce entre ambos), límite `rpm` | hecho (mejora) |
| Plantillas / imágenes (`template ls/load/rm/inspect/save`) | `msks image` (= `msks template`) `ls/import/info/rm/rename/default/check`; import por URL con `--sha256`; formato del original | hecho; `save` = `workspace export` + `image import` |
| Volúmenes persistentes (`volume`) | el `home` de cada workspace persiste; `msks home/root export/import` | hecho |
| Workspace montado del host en la misma ruta | virtiofs (`--share`, `msks mount`), mismas rutas con `run` | hecho (probado en KVM sobre `dfc0cee`) |
| `--clone` (copia privada del repo, original en solo lectura) | `msks run --clone` | hecho (sin probar en un guest real): `--share dir:/run/sandbox/source:ro` y `git clone` a `~/workspace` |
| `--cpus` / `--memory` | `--cpus` / `--mem-mib` | hecho (MiB, no `8g`) |
| `-e/--env`, `--env-file` | en `run` y `exec` | hecho |
| `tui` | `msks tui` | hecho |
| TUI sin argumentos | `msks` (TUI propia: tarjetas, log de red, reglas, carpetas) | hecho; sin comprobar contra el sbx real |
| `completion` | `msks completion bash\|zsh\|fish` | hecho |
| `daemon` (sandboxd) | `msksd` como servicio systemd (`msksd setup`) | hecho |
| `setup` / `version` / `settings` | `msksd setup`, `msks --version`, `~/.config/msks` | hecho |
| `mcp`, `kit`, `env` (experimentales) | — | diferido |
| `skills` | `msks skills` (store, git, import, update; entrega por copia) | hecho |
| `login/logout`, `--cloud`, `attach`, `move`, `schedule`, `ttl` | — | fuera: nube de Docker y cuenta |
| `--page-size` | `kernel-16k` | fuera (Asahi) |


## Matriz sbx 0.55 frente a msks (F1, 13/12)

Fuente: `docs.docker.com/reference/cli/sbx/` (no hay `sbx` en el entorno de desarrollo; el coordinador puede contrastarlo con el binario). Estado: ✔ hecho, ◐ parcial, ✘ fuera (motivo), ⏳ diferido.

| `sbx` | msks | |
|---|---|---|
| `run`, `create`, `exec`, `cp`, `ls`, `inspect`, `stop`, `rm`, `prune`, `df` | `run`, `create`, `exec`, `cp`, `ls`, `info`/`inspect`, `stop`, `rm`, `prune`, `df` | ✔ |
| `reset` (todo) | `msks prune --all [-f]` (para y borra incluso los que corren); `msks reset <ws>` devuelve uno a su imagen | ✔ |
| `diagnose` | `msks diagnose` = `msks doctor` | ✔ |
| `port ls/publish/unpublish` | `msks port ls/publish/unpublish`, misma sintaxis `[[IP:]PUERTO:]PUERTO_SANDBOX[/tcp]`; sin puerto de host usa el mismo número; solo tcp | ✔ |
| `template ls/inspect/rm/load/save` | `msks template ls/info/rm/import/save` (`save`: el disco raíz de un workspace parado, aplanado, pasa a ser una imagen; el home no entra) | ✔ |
| `template prune` | `msks template prune [--dry-run]` (quita las imágenes que ningún workspace usa y que no son la predeterminada) | ✔ (F1b) |
| `settings get/ls/set/unset` | `msks settings …` (`~/.config/msks/settings.json`: `agent.image`, `agent.ask`, `agent.user`, `ssh.retries`) | ✔ |
| `daemon status/start/stop/restart/logs`, `log-level` | `msks daemon …` (systemctl y journalctl; sin `log-level`) | ◐ |
| `policy allow/deny/check/ls/rm` | `msks policy …` | ✔ |
| `policy approval ls/inspect/respond` | `msks policy approval ls/respond/watch <ws>` (= `egress ls/decide/watch`; `--option allow\|deny`) | ✔ (F1b; `inspect` = `ls --json`) |
| `secret set/ls/rm`, `-s/--sandbox` | `msks secret set/ls/rm`, `-s`/`--sandbox` = `--workspace` | ✔ |
| `secret import` | `msks secret import [-s ws] [--dry-run]`: crea un marcador por cada servicio conocido cuya variable (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GH_TOKEN`…) está en el host; el valor no entra al guest | ✔ (F1b) |
| `ls -q`, `--format table\|json\|yaml`, `diagnose --format github-issue` | `msks ls -q`; `--format` global (yaml/json); `msks diagnose --format github-issue` = `doctor` en un bloque Markdown con la versión | ✔ (F1b; sin ejecutar en un host real) |
| `mcp inspect/load/unload` | `msks mcp inspect NAME`; `mcp load/unload <ws> [NAME]` registra o quita los servidores en el agente (`/etc/msks/agent`) de un workspace en marcha | ✔ (F1b; sin probar con los CLI reales) |
| `mcp auth` | — | ⏳ (OAuth interactivo con navegador) |
| `attach [--detach-keys]` | `msks attach <ws> [--detach-keys C-\\]` reengancha la sesión `msks-agent` (pty persistente del agente del guest, sin tmux); `msks agent` la crea o reutiliza (`-c` continúa la última conversación); `msks agent ls` las lista | ✔ (F4; probado con el agente real en el host; sin KVM) |
| Agentes `cursor`, `kiro`, `droid`, `devin` en `run`/`agent` | instalador del proveedor (`curl … \| sh`) bajo demanda, como Node para codex; URLs sin verificar contra los instaladores reales | ◐ (F1b) |
| Agente `docker-agent` | — | ⏳ (binario de Docker, sin canal de instalación abierto verificado) |
| Herramientas del host bajo demanda (no existe en `sbx`) | `msks host-tool allow/deny/ls/rm/log/shim` (ver `docs/host-tools.md`) | ✔ (F3, extensión) |
| `move`, `login`, `setup ssh` | — | ✘ nube de Docker o sin ssh: no aplica |
| `env create/exec/plan/rm/run` + `sbxenv.yaml` | `msks env …` + `msksenv.yaml` (nombre, agente, imagen, cpus, mem_mib, env, ports, setup) | ✔ |
| `mcp add/ls/rm/status` | `msks mcp add/ls/rm/status`: lista local; al abrir un agente se registra con su CLI (claude `mcp add-json`, codex `mcp add`, gemini `mcp add`); sin `mcp auth` | ◐ (sin probar con los agentes reales) |
| `tui` | `msks tui` | ✔ |
| `completion`, `version`, `setup` | `msks completion`, `--version`, `msksd setup` | ✔ |
| `volume create/inspect/ls/rm` | `msks volume create/inspect/ls/rm` + `create|run --volume NAME:/guest[:ro|rw]`: directorio del host (`~/.local/state/msks/volumes/<nombre>`) por virtiofs; sin cuota; el `home` de cada workspace sigue siendo aparte | ◐ (lógica probada; el montaje real, no) |
| `attach`, `login`, `logout`, `move`, `--cloud` | — | ✘ nube de Docker |
| `ttl`, `schedule` | `msks ttl set/ls/rm`, `create|run --ttl`; `msks schedule add/ls/rm/run` (el demonio ejecuta por el agente del guest) | hecho (probado con fake-ch; sin VM real) |
| `kit` | — | ⏳ |
| `skills add/import/ls/rm/update` | igual (store global en el host; `add` acepta además un directorio local) | igual |
| `skills` en el sandbox (ro, vivo) | `create|run --skills off|readonly|readwrite`: share virtiofs del store sobre el directorio del agente (por defecto off); `skills load/unload` copian | igual (sin probar en VM) |
| `ssh remove` | `msks ssh` no deja claves ni known_hosts | ✘ |

## Qué se parece y qué no por dentro

| | `sbx` | msks-rs |
|---|---|---|
| Aislamiento | microVM por sandbox | microVM por workspace (cloud-hypervisor, KVM) |
| Imagen | imagen OCI sobre Debian/Ubuntu + demonio Docker | disco ext4/qcow2 + kernel; Alpine propia (51 MiB `base`, ~400 MiB `dev`) o Debian del original |
| Proxy de red | proxy en el host, política y credenciales | proxy/interceptor propio en `msksd` (hyper+rustls), mismas ideas |
| Memoria | límite por sandbox | balloon con free-page reporting y `idle-reclaim` en el guest |
| Demonio | `sandboxd` | `msksd`: 12 MiB de RSS (el de Python, 150 MiB) |
| Licencia | propietaria | MIT |

## Mejoras sobre `sbx`

- Código abierto; un solo binario por lado, sin Docker en el host.
- Reglas HTTP con método, ruta y query, por workspace, en caliente, con `check` y registro.
- Secretos cifrados con age: el demonio no guarda el valor en claro de forma permanente.
- Proxy LLM que traduce Anthropic ↔ OpenAI, con límite de peticiones por minuto.
- Reclamación de memoria en reposo y aviso si el guest no usa el balloon.
- Import de imágenes por URL con huella; `msks doctor` dice qué instalar en Debian, Fedora y NixOS.

## Pendiente de esta tabla

Ver `PLAN-RUST.md`, sección «Producto final comparable a sbx».

## Verbo a verbo (revisión del 13/12, con `msks --help`)

Igual / mejor / peor / falta. Sin `sbx` aquí: el coordinador lo contrasta.

| sbx | msks | |
|---|---|---|
| attach, cp, create, exec, ls, rm, run, stop, prune, tui, completion, settings, mcp, env, policy, secret, daemon | mismo nombre visible en `msks --help` | igual |
| inspect | `msks info` (alias `inspect`, visible) | igual |
| port | `msks proxy` (alias `port`, visible) | igual |
| template | `msks image` (alias `template`, visible) | igual |
| diagnose | `msks doctor` (alias `diagnose`; sin ejecutar `sudo`) | igual |
| df | `msks storage` (alias `df`) | igual |
| reset | `msks reset <ws>` = un workspace a su imagen; el «todo» de sbx es `msks prune --all` | peor (semántica distinta, documentada en el help) |
| exec / attach / run | por el agente vsock, sin ssh ni tmux; sesiones persistentes | mejor |
| policy | red cerrada por defecto con `balanced`, 403 que dice cómo permitir | mejor |
| version | `msks --version` / `-V` (no hay verbo `version`) | igual (otra forma) |
| setup | `msksd setup` (no `msks setup`) | peor (otro binario, necesita root) |
| move | `msks workspace export/import` entre instalaciones | peor (otro verbo) |
| volume | `msks volume` (directorio compartido, sin cuota) | igual salvo cuota (sin probar en VM) |
| kit | pendiente | falta |
| login, logout, `--cloud` | — | falta (nube de Docker) |

Restos del help limpiados: `ssh` ya no dice «arguments go to ssh»; `stop` y `reset`
tienen descripción; `gui-shortcut` y la GUI se han eliminado.

### Segunda revisión (13/12, tras `msks --help` de la instalación del usuario)

Hecho: `inspect`, `port`, `template`, `diagnose` y `df` son ahora el nombre principal
(los antiguos `info`, `proxy`, `image`, `doctor`, `storage` siguen como alias, sin
mostrarse); existen `msks version` y `msks setup` (= `sudo msksd setup`); `stop`,
`reset`, `template ls` y `template rm` tienen descripción; `gui-shortcut` oculto
(se borra con la GUI); `msks --help` va agrupado (Sandbox / Management /
Experimental / Other) y esconde `forward`, `events`, `key`, `tokens` y `health`.
Un test (`help::tests`) exige que la tabla del help y los subcomandos reales
coincidan, que no queden «claude», «rsync» ni «gui-shortcut» en la ayuda
principal y que los nombres de sbx existan.

Coste estimado de lo que falta (sin ver el `sbx` real; estimación, no medida):
- `skills` (instalar «skills» de agente en un workspace): bajo, ~150 líneas (copiar
  carpetas con `SKILL.md` al directorio de skills del agente, por el agente del guest).
- `kit` (paquetes componibles: imagen + paquetes + env + política): medio, ~300
  líneas sobre `msks env`/`msksenv.yaml` y `policy preset`; hay que decidir el formato.
- `volume` con nombre, `ttl`, `schedule`: medio cada uno (disco extra por virtio-blk,
  caducidad en el demonio, tareas en el demonio); no empezados.
Dime cuáles quieres y en qué orden.
