# Plan: reescribir msks en Rust

Estado: **aprobado**. Implementación en curso en la rama `rust-rewrite`.

## 0. Decisiones tomadas (aprobación del usuario)

- Compatibilidad: API, config, esquema, formato age e imágenes iguales al original; sus tests sirven de conformidad.
- Datos: solo instalaciones nuevas; no se migran datos de un msks Python.
- Distros: Debian/Ubuntu primero; Fedora y NixOS entran en el alcance (fase 9).
- LLM: Anthropic y compatibles con OpenAI.
- macOS fuera. GUI al final.
- **Fase 7 (interceptor y política de red): decidido por el usuario.** Alcance = funcionalidad (msks + lo que aporta sbx), sin aplazar y sin sidecar Python. Se sigue el orden de fases hasta el final; la GUI es la última.

Decisiones de implementación (tomadas por el agente):

- BD: `rusqlite` síncrono tras un hilo/`spawn_blocking`. SQLite no gana nada con async y el esquema se reutiliza tal cual.
- GUI: `iced` (puro Rust, sin Qt). Se revisa al llegar a la fase 11.
- Ubicación del Python: repo git nuevo (sin historial del original). El Python vive en `reference/msks-python/` (ignorado por git) como referencia y banco de conformidad; la historia del repo antiguo, en `reference/original.git`.
- Crates creados por fase, no todos desde el principio: `msks-core`, `msks-vmm` y `msks-testkit` (doble de `cloud-hypervisor` para pruebas) en fases 0-1.
- Edición Rust 2024; sin `unsafe` salvo `setsid`/`kill` en el driver y la futura FFI de NFQUEUE.
- Las pruebas del driver usan un `fake-ch` propio más `qemu-img` y `mkfs.ext4` reales. La microvm del agente no tiene `/dev/kvm`; el arranque real de un guest solo se puede comprobar en el portátil del usuario.


Original: https://github.com/mcdonc/msks (Chris McDonough, MIT, v0.15.2, Python ≥3.14).
La reescritura conserva `LICENSE` (MIT, © 2026 Chris McDonough) y añade
un aviso de atribución en el README y en cada `Cargo.toml` (`license = "MIT"`).

Decisiones ya tomadas con el usuario:

- Plan por módulos y fases, no reescritura de golpe.
- Primero un núcleo mínimo: crear, arrancar y parar una microVM.
- macOS fuera de alcance.
- GUI en la última fase.

---

## 1. Mapa del original

Medido en `reference/msks-python/src/msks/msks` (líneas de Python, sin tests; los tests son otras ~155k).

| Módulo | Líneas | Qué hace | Depende de |
|---|---:|---|---|
| `spec/` | 1.8k | Vocabulario común: `VmSpec`, mounts, egress, tokens, proxies, versión. Hoja del grafo. | nada |
| `model/` | 2.9k | Modelos SQLAlchemy y operaciones: workspaces, secretos, tokens, consentimientos de egress, claves. | spec |
| `migrations/` | 1.3k | Alembic, 25 migraciones. | model |
| `persist.py`, `storage.py` | 1.2k | Acceso a la BD, cuotas y volúmenes por workspace. | model |
| `settings.py`, `config.py`, `configio.py` | 2.1k | Ajustes del demonio (env `MSKSD_*`), fichero de config, primer arranque. | spec |
| `identity.py` | 0.9k | Claves ssh del usuario/workspace. | — |
| `agecrypto.py`, `secretstore.py`, `secretcache.py` | 1.4k | Cifrado age a destinatarios ssh, almacén de secretos. | identity |
| `microvm/` | 2.8k | Driver: lanza cloud-hypervisor, API del VMM (`chapi`), consola serie, virtiofsd por share. | spec |
| `net/` | 5.0k | Tap por VM, tablas nftables, NAT, servidor DHCP, reenviador DNS, consumidor NFQUEUE, conntrack. | spec, consent |
| `consent/` | 0.9k | Coordinador de consentimiento de egress (allow/static/interactive, duraciones, deciders). | model |
| `interceptor/` | 2.0k | Proxy MITM transparente con **mitmproxy embebido**; intercambia sentinelas de secretos por valores; CA propia. | net, model |
| `llm/` | 2.2k | Router/proxy LLM (litellm + traducción Anthropic). Las claves API no entran en la VM. | model |
| `proxies.py`, `bridge.py` | 0.7k | Proxies TCP persistentes (-L / -R). El puente -L lo sostiene el **cliente** por ssh sobre websocket. | net |
| `imagestore/` | 1.4k | Importar archivos de imagen (tar, gz/bz2/xz), catálogo por hash. | spec |
| `events.py`, `hostshares.py`, `conformance*.py` | 1.4k | Bus de eventos, shares del host, chequeo de conformidad de imágenes. | — |
| `server/api/` | ~8k | API REST FastAPI + 3 websockets (events, console, forward), auth por token y por peer-cred. | todo lo anterior |
| `server/` resto | ~10k | `main`, TLS/CA, reload SIGHUP, watcher, `doctor`, `hostsetup` (debian/fedora/macos), helper setuid. | — |
| `client/cli` + `workspaces` + resto | ~14k | CLI `msks`: comandos, ssh/rsync por forward, rest, tablas, secretos, imágenes. | spec, identity |
| `client/tui/` | 13.1k | TUI Textual con navegación espacial, decider de consentimiento. | cli |
| `client/gui/` | 27.8k | GUI de escritorio en PySide6 (Qt). | cli |
| `nix/`, `bootstrap/` | — | Imágenes de guest (Debian/Fedora/NixOS), `virtiofsd-as.c`, scripts de instalación. | — |

Total app ≈ 104.5k líneas. **Casi 60 % es cliente** (GUI 27.8k + TUI 13k).
El demonio y todo lo que necesita la microVM es ~35k.

## 2. Binarios resultantes

Todo lo siguiente corre **dentro de `msksd`**, en un solo proceso (como hoy):
`proxies`, `interceptor` (mitmproxy embebido, un listener por tap), `llm`
(un listener por tap), DHCP, DNS, consumidor NFQUEUE, consent, API.
No hay procesos aparte, salvo los hijos que ya lo son:
`cloud-hypervisor` y un `virtiofsd` por share.

**Dentro del guest no corre nada de msks.** El guest recibe DHCP, DNS y una
CA instalada en la imagen. Todo lo demás (secretos, LLM, egress) va por la red
hacia el tap. Esto no cambia con Rust.

Workspace de Cargo propuesto (valida tu idea; con un ajuste):

```
msks-rs/
├─ crates/
│  ├─ msks-core      # lib: tipos de la API, spec, config, errores, identidad
│  ├─ msks-store     # lib: SQLite, migraciones, secretos (age), catálogo de imágenes
│  ├─ msks-vmm       # lib: driver cloud-hypervisor, virtiofsd, consola
│  ├─ msks-net       # lib: tap, nftables, DHCP, DNS, NFQUEUE, consent
│  ├─ msks-intercept # lib: MITM + sustitución de secretos
│  ├─ msks-llm       # lib: router LLM
│  ├─ msksd          # bin: demonio (API axum + subcomandos setup/doctor)
│  ├─ msks           # bin: CLI y TUI
│  ├─ msks-gui       # bin: GUI (última fase)
│  └─ virtiofsd-as   # bin pequeño: reemplaza el .c (solo si compensa)
└─ docs/ (se conserva la del original como referencia)
```

Ajustes sobre lo propuesto:

- Más de una librería: `msks-core` sola acabaría siendo un cajón de sastre y
  el demonio compila todo junto. Separar `vmm`, `net`, `intercept` y `llm`
  deja compilar y probar cada fase por separado.
- `msks term-popup` pasa a subcomando de `msks` (hoy es otro script).
- `msksd setup` (instalador de host) sí: sustituye a `msks-setup-debian/fedora-host`.
  El `.sh` de bootstrap (`bootstrap/`) se conserva porque corre antes de tener binarios.
- `msks-setup-macos-host` y `server/hostsetup_macos` se descartan.
- Regla del original que se conserva: el cliente no importa nada del demonio salvo
  `msks-core` (hoy `test_layering.py`). En Cargo se impone por dependencias de crate.

## 3. Crates principales

| Necesidad | Crate |
|---|---|
| Async | `tokio` |
| API HTTP/WS | `axum` + `axum-server` (rustls), `tokio-tungstenite` |
| TLS y CA propia | `rustls`, `rcgen` |
| BD | `rusqlite` o `sqlx` (SQLite); migraciones con `refinery` |
| Serde | `serde`, `serde_json`, `serde_yaml` |
| nftables | `nftables` (JSON de `nft -j`) o invocar `nft` |
| Tap/netlink | `rtnetlink`, `tun-tap` |
| DHCP / DNS | `dhcproto`, `hickory-proto` (parseo; el servidor es propio y pequeño) |
| NFQUEUE | `nfq` (libnetfilter_queue) o `nfqueue`; ver riesgos |
| MITM | `hyper`, `rustls`, `rcgen`; valorar `hudsucker` |
| age | `age` (soporta destinatarios ssh), reemplaza ~1k líneas propias |
| Claves ssh | `ssh-key` |
| cloud-hypervisor | cliente HTTP por socket unix (`hyper` + `hyperlocal`); API REST del VMM |
| CLI | `clap` |
| TUI | `ratatui` + `crossterm` |
| GUI (fase final) | `iced` o `slint`; Qt vía `cxx-qt` solo si hace falta reutilizar el diseño |
| ssh/rsync del cliente | invocar los binarios `ssh` y `rsync` (como hoy) |
| Tests | `cargo test`, `insta`, `assert_cmd` |

## 4. Qué se reutiliza tal cual

- **cloud-hypervisor** (binario del paquete, sin cambios; se habla con su API por socket).
- **virtiofsd** (paquete de la distro) y la lógica de `translate-uid/gid` de `fsdaemons.py`.
- **Imágenes de guest y Nix:** `nix/guest-*.nix`, `agent-toolchain.nix`, `image-archive.nix`
  y los scripts del guest se copian sin tocar. El formato de imagen no cambia.
- **`virtiofsd-as.c`** (helper setuid de 1 fichero): se conserva en C al principio;
  reescribirlo en Rust es opcional y de baja prioridad.
- **`bootstrap/*.sh`** y `pinned-sums`.
- **Docs** del original: son la especificación de referencia de comportamiento.
- **`devenv.nix` / `flake.nix`:** se adaptan a una toolchain Rust; el módulo NixOS
  (`nix/module.nix`) se reutiliza cambiando el paquete.

## 5. Compatibilidad con el original

Propuesta: **compatibilidad por contrato externo, no por interno.**

| Área | Propuesta | Se gana | Se pierde |
|---|---|---|---|
| **API REST/WS** | Mismos endpoints, JSON y códigos de cierre (4401/4404/4405/4501) | Puede usarse el cliente Python contra `msksd` Rust y al revés; sirve para pruebas de contraste | Hay que respetar rarezas del original |
| **Config / env** | Mismas claves `MSKSD_*` y mismo fichero | Cambio de demonio sin tocar la config | Ninguno relevante |
| **Imágenes y guest** | Idénticas | Sin reconstruir nada | — |
| **Disco de workspace** (overlay, volumen home) | Mismo layout | Un workspace existente arranca con el demonio Rust | Hay que replicar el layout exacto |
| **Base de datos SQLite** | Mismo esquema (migración 0025 como base) y se lee la tabla de versión de Alembic; el demonio Rust continúa desde ahí | Migración sin pérdida | Cada cambio de esquema futuro divergirá del original; se acepta |
| **Secretos (age)** | Mismo formato de fichero | Los secretos existentes se descifran | — |
| **LLM** | Solo subconjunto: OpenAI-compatible y Anthropic | Mucho menos código que litellm | Proveedores sin soporte directo se pierden |

Recomendación: contrato externo idéntico (API, config, BD, imágenes) y la
suite del original como **conjunto de pruebas de conformidad** contra `msksd`
(fases 1-3 con los tests de API de Python, que son ~155k líneas de especificación ejecutable).
El código interno no se porta línea a línea.

## 6. Fases

Cada fase termina con algo que se ejecuta y se comprueba. Entre fases se
corta con el usuario.

### Fase 0: andamiaje (corta)
- Workspace Cargo, CI local (`cargo fmt/clippy/test`), `rust-toolchain`, licencia y atribución.
- `msks-core` con `VmSpec`, ajustes, errores.
- Comprobación: compila; tests de (de)serialización contra fixtures JSON del original.

### Fase 1: núcleo mínimo — crear, arrancar y parar una microVM
- `msks-vmm`: preparar overlay raíz + volumen home, lanzar `cloud-hypervisor`,
  consultar estado, apagado ordenado, `kill`, limpieza, consola serie.
- `msksd` mínimo: sin API HTTP todavía; un subcomando de depuración o socket unix.
- Sin red (`egress: false`, que el original ya soporta), sin virtiofs, sin secretos.
- Comprobación: con `/dev/kvm` y una imagen del original, la VM arranca, se ve la
  consola con login y `stop` la apaga. Test de integración repetible.
- **Requisito:** `/dev/kvm` y cloud-hypervisor en esta microvm. Hay que verificar si
  la microvm de la mesa permite virtualización anidada. Si no, la comprobación
  real se hace en el equipo del usuario.

### Fase 2: persistencia y API
- `msks-store`: SQLite, esquema del original, tabla de versión.
- `msksd`: API `axum` (workspaces, images, health), auth por token Bearer + socket unix
  con peer-cred, TLS con CA propia.
- `msks` CLI: `create|start|stop|rm|ls|console`.
- Comprobación: el CLI Rust y el CLI Python manejan el mismo demonio; los tests de
  API del original pasan para estos endpoints.
- **Estado (hecho):** SQLite (`tokens`, `workspaces`), API axum por unix socket y
  HTTPS con CA propia, auth Bearer, CLI `msks` (`health|create|ls|info|start|stop|reset|rm|tokens`),
  tests e2e (`crates/msks/tests/e2e.rs`) contra `msksd` + `fake-ch`.
- **Diferido de la fase 2, con fase asignada:**
  - Fase 3: `image` en el create y catálogo de imágenes, `PUT`/`PATCH` de workspace,
    rename, clone, resize, import/export de `home`/`root`, `?owner=`, semilla cidata.
  - Fase 5: mounts (virtiofs) y `console` (websocket).
  - Fase 7: sellado de `alembic_version` (0025), cuando existan todas las tablas
    (`egress_consent` llega en la fase 6; `placeholders`, `secret_*` y `workspace_proxies`
    en las fases 5 y 7). No comprobado: el CLI
  Python contra el demonio Rust; el peer-cred por grupo del socket (requiere
  otro usuario/root).

### Fase 3: imágenes y volúmenes
- `imagestore`: importar archivos y URL de manifiesto, catálogo, verificación de hash.
- Cuotas y reporte de almacenamiento, clonado.
- Comprobación: importar la imagen publicada y arrancarla.

**Estado fase 3 (cerrada):** hecho y probado con `fake-ch` y herramientas reales (`qemu-img`, `mkfs.ext4`, `resize2fs`, `mkisofs`): catálogo e import de imágenes (archivo local; gz), storage, rename, PUT/PATCH 405, `?owner=`, clone, resize, GET/PUT de home y root, semilla cidata (clave, usuario, zona horaria, payload).
Queda fuera, asignado: URL como origen de imagen y zstd (fase 9); tests de xz/bz2 (fase 9); rebase del overlay importado sobre la base actual (hoy solo se acepta con la misma base; fase 9); comandos CLI para home/root (fase 5, con el cliente de streaming); renovación de la semilla y marcas `seed-ca.sha`/`seed-mounts.sha`, bloques CA, LLM y mounts de la semilla (fases 5, 7 y 8, vía el parámetro `extra` de `seed.rs`); eventos `image.changed`/`workspace.*` (fase 5).

### Fase 4: red del guest
- `msks-net`: tap, nftables por VM, NAT, DHCP, DNS (`host.msks`, `secretprobe.msks`).
- Modo `allow` primero.
- Comprobación: el guest hace `curl` al exterior; otro workspace no es alcanzable;
  el guest no ve los puertos del host.

**Estado fase 4 (modo `allow`, hecho; la prueba real posterior sobre 5d1807d, ver «Prueba real», cubrió tap, nft, DHCP/DNS y aislamiento entre 2 VMs; el texto siguiente es el estado en su momento):** `msks-net` con cálculo de direcciones (mismas derivaciones que el original), generación de nft (tabla base + tabla por VM, bloqueo de 53/853), `ip`/`nft` por proceso, servidor DHCP, códec y reenviador DNS (`host.msks`, `secretprobe.msks`) y `NetManager` (attach/detach), cableado en el driver (NIC con tap y MAC deterministas) y `MSKSD_EGRESS_*` en `NetSettings`. Probado: unit tests de todo, DHCP/DNS sobre sockets reales en loopback, `NetManager` con `ip`/`nft` falsos (incluye el rollback). No probado: tap/nft/bind de 67 y 53 reales (necesitan root; los cubre `scripts/real-vm-test.sh` dentro del contenedor, que ahora comprueba además la semilla cidata). «Otro workspace inalcanzable» lo da la regla `oifname tap drop` pero aún no hay test con dos VMs. Diferido: consentimiento (NFQUEUE, sets), interceptor y proxies en la tabla (fases 6-8); lectura de `/etc/resolv.conf` con stub `127.0.0.53` fuera del contenedor sin verificar.

### Fase 5: shares, proxies y acceso
- virtiofsd por share con la traducción de uid/gid; helper `virtiofsd-as`.
- Proxies persistentes (-L / -R) y `msks forward`, `ssh`, `rsync`.
- Websockets: events, console, forward.
- Comprobación: montar un directorio del host, `ssh` y `rsync` funcionando.

**Nota cidata:** el kernel de prueba de cloud-hypervisor no trae iso9660 (comprobado por el usuario); `real-vm-test.sh` lee el disco en crudo. Los kernels de las imágenes del original sí lo traen (`isofs` en `nix/guest-debian.nix`, `guest-fedora.nix`, `guest-nixos-configuration.nix`; docs/images.md), así que cloud-init monta la semilla allí.

**Estado fase 5 (hecha; después hubo prueba real de arranque, pero virtiofs en el guest sigue sin probar; el texto siguiente es el estado en su momento):** mounts (vocabulario, plan con `MSKSD_MOUNT_HOST_ROOTS`, virtiofsd y dispositivos `fs`, renovación de semilla por `seed-mounts.sha`, `POST /workspaces/{id}/mounts`, `mount_issues`); bus de eventos y `/events` (`msks events`); websockets `console` y `forward` (`msks console`, `msks forward` por stdio o `--listen`); proxies persistentes `-L/-R` (tabla `workspace_proxies`, API `/proxies`, listeners, admisión nft atómica en la cadena `ingress`, `msks proxy add/ls/rm`, eventos `proxy.*`); `GET /workspaces/{id}/ssh-key`, `msks ssh` y `msks rsync` (ssh/rsync del sistema con ProxyCommand `msks forward`, known_hosts propio que rota con `seed_epoch`; firma el agente ssh del operador o `MSKSC_IDENTITY_FILE`); `msks home|root export|import` con cliente en streaming. Probado: tests unitarios y e2e con fake-ch y con `ssh`/`rsync` falsos. No probado: virtiofsd real, montaje en el guest, `-R` con tap real, ssh real contra un guest. Diferido: carril `virtiofsd-as` (dueño distinto del uid del demonio; necesita un helper con privilegios, sin root aquí, fase 9); del `msks ssh` original no se portan el puente de agente (`-A` lo gestiona ssh), los pines de sesión ni los registros de sesiones TUI (fase 9/GUI); `disk_epoch` del ssh-key responde 0. Nota de memoria: los e2e de home no suben 2 GiB con curl en RAM; ejecutar los tests crate a crate con `CARGO_BUILD_JOBS=1`.

### Fase 6: consentimiento de egress
- NFQUEUE, modos `static` e `interactive`, duraciones, bus de eventos,
  decider de línea de comandos.
- Comprobación: un `curl` del guest queda retenido hasta el veredicto; allow/deny/timeout.

**Estado fase 6 (hecha; la prueba real sobre 5d1807d dio OK a los modos static e interactive con decider; el texto siguiente es el estado en su momento):** tabla `egress_consent` (ciclo pending→allowed|denied|expired|revoked, duraciones, deduplicación, prune, etiquetas HMAC con `MSKSD_AUDIT_HMAC_KEY`); gramática de la lista permitida y `EgressPolicy` en `msks-core`; tabla nft por VM con sets `allows_any`/`allows_port` (static e interactive) y `rejects`/`rejects_flow` (interactive), regla `queue num N` sin `bypass` (cierra en fallo); cliente nfnetlink_queue crudo en Rust (sin libnetfilter_queue); puerta DNS (NXDOMAIN, LEARN con tope de TTL, memoria nombre↔IP, caché, retirada de pines en IP compartida); consumidor de flujos (caché de veredictos, duplicados en vuelo descartados, pin allow / reject, RST por flujo si la IP es compartida); `NetManager` con política por workspace, cola = `queue_base`+slice (se enlaza antes de que la cadena la referencie), `apply_policy` por intercambio atómico, `clear_consent_dest` con `conntrack -D`; motor en `msksd` (holds con timeout, memoria de sesión, registro de deciders por el websocket `/events` con el frame `egress.decider`, eventos `egress.request|resolved|rules`, reaping al arrancar, prune horario, fail-close al parar/borrar/cambiar de modo); API `GET /workspaces/{id}/egress`, `PUT …/egress/policy`, `GET|POST|DELETE …/egress/requests[/{rid}]`; CLI `msks egress show|mode|ls|decide|revoke|watch`. Probado: unit tests de cada pieza (nft como texto, mensajes netlink, puerta DNS, consumidor, motor con decider simulado) y e2e con fake-ch de la superficie de API/CLI (modo, lista, errores 400/404). No probado: nft real, bind real de NFQUEUE, conntrack, el flujo completo guest→cola→veredicto (necesitan root/KVM; `scripts/real-vm-test.sh` ahora lo comprueba con un guest en static y otro en interactive, sin ejecutar aún). Diferido: reaplicar pines `forever` por IP literal al arrancar (cubierto porque `hold` consulta antes el veredicto vigente en la BD); `retract` borra solo `allows_any` (no los pines por puerto); el aviso de «sin decider» no se muestra en la CLI.

**Estado fase 7 (hecha, sin probar con nft ni guest reales):** `msks-age` (age ssh-ed25519/ssh-rsa; descifra los fixtures del original); tablas y operaciones de secretos en `msks-store`; API `/secrets` (mint, list, renew, revoke, audit, pending, unlock, probe, coverage) con caché de plaintext (ventana `MSKSD_SECRET_STORE_UNLOCK_TIMEOUT_S`, modo sesión con 0) y barrido de caducidad; CLI `msks secret`; interceptor propio en `msksd` (`interceptor.rs`: hyper + rustls, un listener por tap en `tap_ip:interceptor_port`, destino por `SO_ORIGINAL_DST`, SNI leído del ClientHello sin consumirlo, gate por nombre con el orden del original, splice si ningún placeholder cubre el nombre, MITM con hojas ECDSA P-256 de `interceptor-ca.crt`, swap en cabeceras y query, `secret.swap|sighting`, 403/423/502 con los textos del original, 403 legible aunque el gate deniegue); armado por reconciliación (cada 5 s y al instante tras mint/renew/revoke/coverage/expiry) con `NetManager::apply_interception` (nft: redirect tcp 80/443, drop udp 443, input al puerto); sonda `secretprobe.msks` (HTTPS con CA propia en `probe_port`, basic auth `msks:msks`, responde `ok`); CA y bundle plegado en la semilla (`/etc/msks/interceptor-ca.crt`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, `GIT_SSL_CAINFO`, update-ca-certificates/update-ca-trust). Extensión sbx hecha: reglas HTTP de denegación `MSKSD_HTTP_DENY` (`[MÉTODO ]host[/ruta][?query]`, `*`/`**`), globales a todo el demonio, evaluadas en el proxy tras el gate; la regla que deniega va en el 403 y en el log. Probado: unit tests (SNI sobre un ClientHello real, dests, allowlist, reglas HTTP) y tests del proxy sobre sockets locales: swap en cabecera+query, 423 con caché fría, 403 en static, y HTTPS completo hasta la sonda (MITM, CA, swap, verificación ascendente); e2e de CLI con fake-ch. No probado: nft real (nat prerouting en tabla `inet`), `SO_ORIGINAL_DST` real, que el guest confíe en la CA (semilla en Alpine/Debian/Fedora), NFQUEUE. Diferido: HTTP/2, WebSocket/upgrades, swap en cuerpos (el original tampoco), reenvío de la auditoría al registrarse un decider, reglas HTTP por workspace/allow, inyección de cabecera por servicio, UDP/ICMP bloqueados con regla explícita y regla de localhost por puerto (la postura actual de la tabla nft sigue la política general), registro estructurado de la regla que decidió cada conexión (solo log), pines/probe CA persistente (se regenera en cada arranque).

### Fase 7: secretos e interceptor
- `age`, almacén de secretos, sentinelas.
- MITM transparente con CA propia, sustitución en el cable, sonda `secretprobe`.
- Comprobación: la VM nunca ve el valor; el servicio externo lo recibe; fail-closed con 502.

**Decisión (usuario): quiere un proxy cuyo resultado se parezca a las funciones de sbx (Docker Sandboxes) y de msks.** Descartadas la D (aplazar) y la C (sidecar Python). `mitmproxy_rs` no sirve (solo trae WireGuard y redirección local; `publish = false`).

**Elección: proxy propio (opción B): hyper + rustls + rcgen + tokio.** Motivo: el modo transparente (destino por `SO_ORIGINAL_DST`/nft, SNI leído del ClientHello, listener por tap) obliga a rehacer el bucle de aceptación aunque se usara `hudsucker`, que además solo hace proxy explícito por `CONNECT`. Con piezas propias se controla el TCP no HTTP, el DNS y la política en un solo motor. Riesgos conocidos: HTTP/2, longitud de respuestas sin marco, upgrades (websocket) y el coste (~3-5 semanas).

**Tabla de funciones** (sbx según su documentación: docs.docker.com/ai/sandboxes/security, .../configuration/credentials y .../ai/governance/local/network-rules; leída. «Sintaxis de reglas» enlazada en esas páginas no la pude abrir: lo de `*`/`**` sale de los ejemplos y de lo que dijo el usuario, a confirmar). ★ = sbx lo tiene y msks no: se añade como extensión; msks conserva su API y su config tal cual.

| Función | msks (original) | sbx | Qué haremos |
|---|---|---|---|
| Postura por defecto | Modo por workspace: `allow`, `static`, `interactive` | Denegar por defecto (presets Open/Balanced/Locked Down) | Mantener los modos de msks; ★ preset «locked-down» como modo nuevo de ajustes (deny + aprobación) |
| Reglas por dominio | Lista permitida por workspace (nombre exacto o sufijo con punto) | allow/deny por host; comodines `*` y `**`; puerto en la regla | Conservar la lista de msks; ★ añadir comodines `*` (una etiqueta) y `**` (cualquiera), reglas deny con precedencia sobre allow, y puerto |
| Reglas por IP/CIDR | Especificaciones de dirección contra el destino original | IP y CIDR | Conservar |
| Alcance de reglas | Por workspace | Globales o por sandbox | ★ reglas globales además de las del workspace |
| Reglas HTTP (método, ruta, query) | No | `--method`, `--path`, `--query` | ★ Evaluar en el proxy (solo donde se descifra); deny de ruta sobre allow de host |
| Consentimiento ante lo no cubierto | `interactive`: retiene el flujo hasta el veredicto (decider) | Bloquea y pide aprobación al usuario | Conservar (fase 6) |
| Inyección de credenciales | Placeholders `age`: sustituye sentinela por secreto en cabeceras y query, solo hacia el allowlist del placeholder; sin cuerpos | Sentinela en la VM; el proxy pone el valor real solo hacia dominios permitidos | Conservar; ★ opción de inyectar la cabecera de autenticación por servicio (el guest ve solo el marcador) |
| Descifrado selectivo | Solo destinos cubiertos por un placeholder; el resto se retransmite sin descifrar (splice) | Proxy HTTP/HTTPS con CA propia | Conservar el splice; CA propia ya existe |
| Fronting de dominio | Host pinado al SNI | — | Conservar |
| TCP no HTTP | Consentimiento por NFQUEUE (nombre aprendido por DNS) | Reenvío transparente sujeto a política (p. ej. SSH con puerto) | Conservar NFQUEUE; ★ reglas con puerto aplicadas a TCP no HTTP también en el proxy |
| DNS | Reenviador propio por tap; NXDOMAIN fuera del allowlist en `static` | Resolutor interno que aplica la política | Conservar; ★ aplicar comodines y deny también al DNS |
| UDP | Se cortan 443/UDP (QUIC) solo con el workspace armado; el resto sigue la política general | Bloqueado salvo opción experimental con regla | ★ UDP bloqueado por defecto con regla explícita para permitirlo (fase 6/7) |
| ICMP | Sin regla propia documentada | Bloqueado siempre | ★ Bloquear ICMP saliente por defecto |
| Localhost del host | El guest no ve puertos del host (input solo DHCP/DNS); `host.msks` | Bloqueado salvo regla (`localhost:<puerto>`) | Conservar y ★ regla explícita por puerto para abrirlo |
| Aislamiento entre VM | nftables por VM | Sin comunicación directa entre sandboxes | Conservar |
| Log y auditoría | Eventos (`secret.sighting`, egress) | `policy log` con regla y motivo | Conservar eventos; ★ registro de la regla que decidió cada conexión |
| Proxy ascendente | NAT directo | Respeta el proxy del sistema | ★ Fase 9, opcional (HTTP/SOCKS) |

Orden de trabajo de la fase 7: (1) motor de política común (reglas, comodines, precedencia) usado por DNS, NFQUEUE y proxy; (2) proxy transparente con splice y descifrado selectivo; (3) sustitución de sentinelas; (4) extensiones de sbx (reglas HTTP, globales, puertos, UDP/ICMP, localhost). Lo que dependa de root, KVM o red real se prueba con tests de unidad y red simulada, y se declara el resto como sin probar.

**Estado fase 8 (hecha, sin probar en guest ni contra proveedores reales):** `crates/msksd/src/llm.rs`: lista de modelos (`llm_models` YAML o `MSKSD_LLM_MODELS` con la gramática del original: `provider/model:api_base:api_key`, marcadores `file:`/`cmd:`, dicts con claves kebab/snake y `params`, bases por defecto de los proveedores conocidos, modo passthrough `*`); un listener por tap en `tap_ip:MSKSD_LLM_PORT` (8770), sin superficie si la lista está vacía; rutas `GET /v1/models`, `POST /v1/chat/completions`, `/v1/embeddings` (entradas estilo OpenAI, `Authorization: Bearer`) y `POST /v1/messages` (entradas Anthropic, `x-api-key`, `anthropic-version` 2023-06-01 por defecto, `anthropic-beta` reenviado); el modelo lógico se reescribe al id del proveedor y un nombre desconocido cae a la primera entrada; el guest no ve nunca la clave y la conexión ascendente la hace el demonio (independiente del egress); nft admite el puerto solo desde el guest hacia su tap; la semilla escribe `/etc/profile.d/msks-llm.sh` (`MSKSWS_BASE_URL` desde la puerta de enlace, `MSKSWS_API_KEY` marcador). Probado: gramática y parseo, y el proxy contra un upstream local (clave, reescritura de modelo, x-api-key, rechazo de forma equivocada, lista de modelos), regla nft. No probado: TLS contra proveedores reales, streaming SSE real (se reenvía el cuerpo en streaming por hyper, sin test), el guest. Diferido: traducción OpenAI↔Messages (LiteLLM) —una entrada Anthropic solo sirve `/v1/messages` y una OpenAI solo `/v1/chat/completions`—, `rpm` por entrada, recarga por SIGHUP (fase 9), tokens por workspace (el original identifica por tap, igual aquí).

### Fase 8: proxy LLM
- Router OpenAI-compatible y Anthropic, tokens por workspace.
- Comprobación: un harness del guest llama al LLM sin tener la clave.

**Estado fase 9 (hecha, sin probar en un host real):** `crates/msksd/src/host.rs`: `msksd doctor` (filas ✓/⚠/✗ con pistas apt/dnf, código de salida ≠0 con errores) y `msksd setup` (`--dry-run`, `--uplink`, `--root` para preparar un árbol; usuario `msksd`, grupo `msks`, unidad, sysctl, módulos, config que se conserva, descarga de cloud-hypervisor con sha256; `--uninstall`); en NixOS `setup` solo remite al módulo. SIGHUP relee la config y cambia la lista de modelos LLM (`Llm::set_models`; el resto de ajustes sigue pidiendo reinicio). `dist/msksd.service` y `dist/nixos/module.nix`. Probado: tests de `host::` con un host falso y modo `--root`, doctor y `setup --dry-run` con el binario, test de `set_models`. No probado: `setup` real (root, apt, systemctl), Fedora, el módulo NixOS (sin `nix`; escrito a ciegas), que SIGHUP llegue desde systemd. Diferido: importar imágenes por URL/zstd, tests xz/bz2, rebase del overlay, `virtiofsd-as`, reglas por distro, proxy ascendente HTTP/SOCKS, recarga en caliente de reglas de egress.

### Fase 9: operación del host
- `msksd setup` (Debian/Fedora), `msksd doctor`, unidad systemd, recarga SIGHUP,
  módulo NixOS.
- Comprobación: instalación limpia en Debian.

**Estado fase 10 (hecha, sin probar en terminal real ni contra un demonio vivo):** `msks tui` (`crates/msks/src/tui.rs`, `ratatui` 0.29 + `crossterm`): pestañas Workspaces, Secrets, Images y Egress (reglas del workspace seleccionado en JSON), refresco cada 3 s, `s`/`x` arrancan y paran el workspace, `r` refresca, ←/→/Tab cambian de pestaña, ↑/↓ seleccionan, `q`/Esc salen siempre (un solo foco, sin trampas). Probado: filas por pestaña, navegación (ciclo de pestañas, pestañas vacías, salida) y render con `TestBackend`. No probado: el bucle con terminal real y la API viva. Diferido: panel de decider (consentimiento pendiente: allow/deny interactivo), acciones sobre secretos, crear workspaces, terminales embebidas.

### Fase 10: TUI
- `ratatui`: árbol de workspaces, secretos, imágenes, decider. Navegación espacial
  (sin trampas de foco), como exige `AGENTS.md` del original.

**Estado fase 11 (EN CURSO, compila y arranca):** decisión: GUI con `iced` 0.13 (renderer `tiny-skia`, sin wgpu, para gastar menos memoria) como feature opcional `gui` de la crate `msks` (`msks gui`), reutilizando `Client` y `tui::rows_from_json`. Hecho: `crates/msks/Cargo.toml` (dependencia opcional `iced` + feature `gui`), `crates/msks/src/gui.rs` (pestañas, lista, Start/Stop, refresco cada 3 s, 3 tests), `mod gui` y subcomando `Gui` con `#[cfg(feature = "gui")]`. `main` ya no es `#[tokio::main]`: crea el runtime a mano y `msks gui` se lanza antes, porque iced ocupa el hilo principal y trae su propio runtime tokio. Arreglado: la pestaña Egress no cargaba nunca (el workspace salía de la selección de la pestaña 0, que se borra al cambiar de pestaña); ahora se guarda el id del workspace seleccionado. Probado: `cargo clippy`/`cargo test -p msks --features gui` limpios; en X11 (Xvfb, con `libX11`/`libXcursor`/`libXrandr`/`libXi`/`libxkbcommon` en `LD_LIBRARY_PATH`) contra `msksd` + `fake-ch` con 3 workspaces: la lista se ve, seleccionar + Start pasa el workspace a `running` en el demonio, Egress muestra las reglas del seleccionado. No probado: Wayland, un escritorio real. Panel decider hecho: con un workspace seleccionado la ventana abre `/events`, se registra como decider (`egress.decider`; sin decider el demonio deniega al instante) y reconecta cada 3 s si se pierde; las peticiones retenidas salen en una banda sobre las pestañas con «Allow once», «Allow 15m», «Allow forever» y «Deny» (`POST …/egress/requests/{id}`); `egress.resolved` las quita. El resultado de una acción (ok o error) se queda hasta la siguiente acción; un error de carga se borra con la siguiente carga buena. La pestaña Egress es texto monoespaciado. Probado: tests de unidad (frames → mensajes, deduplicación de la repetición, estado) y en Xvfb que el decider se conecta sin rechazo, Start, «start ok» y el error 503 siguen visibles tras el refresco. No probado: una retención real (necesita NFQUEUE/tap, root y KVM). Página de secretos hecha: lista con alcance/nombre, destinos, caducidad y `locked`/`open` (selección por id, se mantiene al reordenar y se suelta si el secreto desaparece); Renew con TTL en segundos; Revoke pide confirmación; formulario Mint (nombre, destinos separados por coma o espacio, TTL opcional, valor oculto, «solo el workspace seleccionado») que valida antes de enviar, borra el valor tras acuñar y muestra el sentinela una vez con botón Copy. Probado: tests de unidad (cuerpo del mint y sus errores, filas, selección, confirmación, sentinela) y en Xvfb contra `msksd` + `fake-ch`: mint con TTL, renew 7200 s (caducidad = ahora + 2 h en `msks secret ls`) y revoke confirmado (desaparece en el demonio). No probado: el botón Copy (portapapeles X11). También: la columna de secretos de la TUI leía `unlocked`, que la API no devuelve; ahora lee `locked`. Unlock hecho: botón «Unlock…» en la pestaña de secretos, el mismo flujo que `msks secret unlock` (la lógica de descifrado sale a `secret::open_pending`, compartida con la CLI): primero `GET /secrets/pending` (si nada está bloqueado no lee la clave), luego la clave de `MSKSC_IDENTITY_FILE`; si está cifrada, la ventana pide la frase en un campo oculto (con foco), que se borra tras cada intento, al cancelar o al cambiar de pestaña; el descifrado corre en `spawn_blocking` (el KDF de la clave) y sube los valores con `POST /secrets/unlock`. La línea de estado nombra lo abierto, lo que sigue bloqueado (no es de esta clave) y lo ilegible (re-acuñar). Probado: tests de unidad (`open_pending` con claves de `ssh-keygen`: propia, ajena, ciphertext roto, fila ya abierta, frase mala y buena; línea de estado; limpieza de la frase) y en Xvfb contra `msksd` + `fake-ch` con ventana de desbloqueo de 5 s y clave ed25519 cifrada: frase mala → «the private key's passphrase is wrong», frase buena → `*/GH` pasa de `locked` a `open` en la GUI y en `msks secret ls`, evento `secret.unlock` en el demonio. Desbloqueo automático hecho (como el original): al arrancar la ventana lanza el mismo flujo; calla si no hay nada bloqueado o no hay `MSKSC_IDENTITY_FILE`, pide la frase como mucho una vez por sesión (después lo dice en la línea de estado y solo «Unlock…» vuelve a preguntar) y, si el demonio no responde, se reintenta una vez con la siguiente carga buena. Un solo desbloqueo en vuelo a la vez. El aviso de la frase pasa a una banda sobre las pestañas (el automático pregunta desde cualquier pestaña), así que cambiar de pestaña ya no lo borra; se borra tras cada intento y al cancelar. Probado: tests de unidad (silencio, una sola pregunta, el botón vuelve a preguntar, reintento único tras caída) y en Xvfb contra `msksd` + `fake-ch`: clave sin frase → abre su secreto sin aviso (cubre lo que faltaba); clave cifrada → aviso en la pestaña Workspaces, frase → `open`; GUI arrancada con el demonio parado → al levantarlo desbloquea sola. Coverage hecha: la pestaña Workspaces muestra la cobertura de secretos de cada workspace (`secrets: all`: también toma los placeholders de todo el demonio; `secrets: scoped`: solo los acuñados para él) y un botón la cambia en el seleccionado («Only scoped secrets» / «Take all secrets», `PUT /workspaces/{id}/secret-coverage`, lo mismo que `msks secret coverage`); sin selección el botón está desactivado. Probado: tests de unidad (filas con la cobertura, `all` por defecto, el id sigue siendo la última columna al seleccionar) y en Xvfb contra `msksd` + `fake-ch` con dos workspaces: alpha pasa a `scoped` y vuelve a `all` en la GUI y en el demonio, beta no cambia. Imágenes hechas (el catálogo local): la pestaña Images lista ref, `default`, prefijo de 12 del hash y fecha de import (UTC al minuto), ordenada por ref y, dentro de un ref, la importación más nueva primero (el orden de la GUI Python); selección por hash completo; «Make default» (`POST /images/default` con el hash; si ya lo es, lo dice sin llamar), «Remove» pide confirmación (`DELETE /images/{hash}`; un 409 «workspace … boots this image» sale en la línea de estado y la selección se mantiene) e «Import» con una ruta que lea el demonio (`POST /images`, como `msks image import`; uno a la vez; la ruta se borra al importar). La GUI Python importa solo desde el canal publicado; el demonio Rust aún no acepta URL (fase 9), así que el grupo publicado queda diferido. También: la fila de imágenes de la TUI leía `size` e `id`, que la API no devuelve; ahora muestra ref, `default` y prefijo del hash. Probado: tests de unidad (orden y celdas, acciones sin selección, confirmación, imagen borrada fuera, ruta vacía; fila de la TUI) y en Xvfb contra `msksd` + `fake-ch` con dos archivos sintéticos: import por la GUI, default pasa a deb:12 en el demonio, remove confirmado de alp:1.0, y remove de deb:12 con un workspace encima → 409 visible y selección intacta. Terminal hecha (primer paso): pestaña Terminal que abre `msks ssh <workspace>` (este mismo binario, como la GUI Python) en un pty dentro de la ventana; `crates/msks/src/guiterm.rs`: `alacritty_terminal` 0.25 guarda la pantalla y su bucle de eventos lleva el pty; se dibuja en un `canvas` de iced (feature `canvas`, sigue `tiny-skia`, sin wgpu; se descartó `iced_term` porque activa wgpu), una celda = un glifo con avance fijo (14 px, celda 8,4×18), 256 colores + truecolor, negrita, subrayado, inverso, cursor; `TERM=xterm-256color`, `COLORTERM=truecolor`; el tamaño del grid sigue al canvas (resize al pty); teclas → bytes (Ctrl+letra, Alt, flechas en modo app, F1–F12, PgUp/PgDn…), Ctrl+Shift+V pega (bracketed paste si el programa lo pide). Una terminal a la vez; Close cuelga al hijo; al salir el hijo queda la última pantalla y lo dice la línea de estado. Probado: tests de unidad (teclas, pegado, paleta; un hijo real en el pty: salida, entrada, tamaño y TERM) y en Xvfb contra `msksd` + `fake-ch` con un `ssh` falso en el PATH que abre bash local (la cadena GUI → `msks ssh` → pty es la real; los argumentos de ssh salen bien): eco, colores, negrita, Ctrl+C, historial con ↑, `less` con PgDn, redimensionar la ventana (stty size pasa de 35×119 a 20×80) y `exit`. No probado: una VM real (necesita KVM), pegar (portapapeles X11). Pendiente: scrollback con la rueda, selección y copia, ratón, varias terminales (pestañas), métricas de la fuente reales.

### Fase 11: GUI (la última)
- Elección de toolkit según lo que pida el usuario.
- Páginas de workspaces, secretos, imágenes, decider y terminales.

## 7. Qué queda fuera (por ahora)

- macOS: Lima, `hostsetup_macos`, `msks-setup-macos-host`.
- La capa de empaquetado Python (wheel, alembic, hatch).
- Proveedores LLM más allá de los dos soportados.
- Infraestructura interna del original: gates de grafo de imports, complexity,
  jscpd. En Rust se sustituyen por `clippy`, `cargo deny` y la estructura de crates.
- Dictado (`server/assets/dictation`), screenshots y la ficha de agente
  (`agentcard.py`, `screenshot*.py`): se decide después de la fase 9.

## 8. Riesgos

1. **Interceptor (fase 7), el mayor.** El original usa mitmproxy 12 embebido y
   depende de sus internos. En Rust no hay equivalente. Hay que construir un MITM
   transparente con `hyper`+`rustls`+`rcgen` (HTTP/1.1 y HTTP/2, websockets, hojas de
   certificado al vuelo). Es viable, pero es la pieza que más se subestima.
2. **NFQUEUE.** El original lleva un binding propio sobre `libnetfilter_queue`
   (`nfqbind.py`, 354 líneas). Los crates Rust son menos usados; puede hacer falta un
   binding mínimo con `libloading`. Debe cumplir el requisito de solo `CAP_NET_ADMIN`.
3. **Cobertura de comportamiento.** Hay mucha lógica con parches por incidencias
   (más de 1.450 issues/PRs). La conformidad contra los tests Python se vuelve la
   red de seguridad; sin ella hay que redescubrir los casos esquina.
4. **Pruebas reales.** Exigen KVM, tap, nftables y capacidades. La microvm de esta
   mesa quizá no las permita. Puede que solo se compruebe por completo en el equipo del usuario.
5. **GUI.** 27.8k líneas de Qt. El toolkit Rust elegido decide cuánto se parece al original.
6. **Mantener el paso.** El original sigue vivo y cambia cada día. Hay que fijar una
   versión de referencia (`v0.15.2` o el commit actual) y no perseguirla.
7. **LLM.** litellm cubre decenas de proveedores. Con solo dos, algunos usuarios del original no migran.
8. **Licencia.** MIT exige conservar el aviso. Se conserva `LICENSE`; si se copian
   ficheros Nix o scripts, mantener su cabecera.

## 9. Preguntas abiertas para el usuario

1. **Compatibilidad:** ¿contrato externo idéntico (API, BD, imágenes) como propone la sección 5, o prefieres libertad de diseño y romper compatibilidad?
2. **Convivencia:** ¿el demonio Rust debe poder reemplazar al Python sobre los mismos datos (BD y discos de workspace), o basta con instalaciones nuevas?
3. **Hardware de prueba:** ¿tienes un equipo Linux con `/dev/kvm` donde probar las fases 1 y siguientes? ¿Esta microvm admite KVM anidado?
4. **Interceptor:** resuelta: alcance completo, proxy propio (ver fase 7).
5. **LLM:** ¿bastan OpenAI-compatible y Anthropic?
6. **Distros:** ¿solo Debian primero (Fedora y NixOS después)?
7. **GUI:** ¿Qt (más fiel al original) o un toolkit Rust nativo como `iced`/`slint`?
8. **BD:** ¿`rusqlite` síncrono (más simple) o `sqlx` asíncrono?
9. **Nombre y ubicación:** ¿el código Rust va en esta misma carpeta junto al Python original o se mueve el Python a `reference/`?
10. **Fase 0:** ¿empiezo por el andamiaje y la fase 1 en cuanto apruebes?

## Prueba real (script `scripts/real-vm-test.sh`, sobre 5d1807d, 2026-12)
PASS completo del usuario en su PC (Fedora, cloud-hypervisor v54.0, kernel ch-release-v6.16.9-20261001). OK en real: arranque, semilla cidata, DHCP/DNS/egress, bloqueo de un puerto del host y del DNS externo, aislamiento entre 2 VMs, modos static e interactive (decider), apagado ACPI, restart/reset/delete. Detalles del log: (1) warning `ca_pem is never used`: solo lo usan los tests; ahora `#[cfg(test)]`. (2) `SEED-USER-DATA` duplicado: no es un fallo; el user-data incrusta el script per-boot (`/var/lib/cloud/scripts/per-boot/40-msks-keys`, `seed.rs`), que lleva su propio `#!/bin/sh` y `key=`.

**Ampliación de `scripts/real-vm-test.sh` (escrita sin KVM; `real-vm-test.sh` completo dio PASS después, sobre 3d34a7d y a432998, pero el registro no detalla los pasos de `real5`, así que no los doy por probados uno a uno):** nuevo paso `real5` con un guest que, además de selftest, ejecuta órdenes por la consola serie (`X <tag> <base64>`). Cubre: CA del interceptor en la semilla (`SEED-CA`, también en real1) y de confianza en el guest; sentinela de `msks secret probe` cambiado por la credencial real contra `https://secretprobe.msks/` (y una credencial falsa rechazada); proxy LLM contra un upstream falso en el contenedor (`MSKSD_LLM_MODELS`; el guest nunca ve `sk-realkey-123`); proxy `-R` (puerto 7001 del gateway → 127.0.0.1:8099 del contenedor); `msks ssh` y `msks rsync` (sshd y rsync se instalan con `apk` en un chroot del rootfs; clave de prueba generada); share virtiofs si el contenedor tiene `virtiofsd` >= 1.13 (Debian 12 trae uno viejo: lo normal es SKIP, y se imprime «SKIPPED»). Riesgos conocidos: el kernel de prueba puede no traer virtiofs; `ssl_client` de busybox debe leer `/etc/ssl/certs/ca-certificates.crt`; el proxy `-L` sigue sin puente (la fila sale `failed`), así que no se prueba.

**Estado bloque 2a (diferidos, hecho):** zstd en `msks-images` (`ruzstd`, Rust puro) y tests de bz2/xz/zstd (`18856bd`). Proxy ascendente (`crates/msksd/src/upstream.rs`, `MSKSD_UPSTREAM_PROXY` http/socks5 con auth, `MSKSD_UPSTREAM_NO_PROXY`) usado por el LLM y el interceptor (splice y MITM). Con proxy ascendente el interceptor conecta por nombre (SNI) y deja que el proxy resuelva, así que no fija la IP del destino original; la sonda va directa. Import de imágenes por URL (`fetch.rs`, http/https, hasta 5 redirecciones, tope 64 GiB, `--sha256` opcional; el fichero descargado se borra siempre). Probado: tests de unidad de `upstream` (5) y `fetch` (2) con servidores locales, clippy limpio. No probado: proxy real HTTP/SOCKS externo, descarga TLS real, import por URL de extremo a extremo con el demonio.

**Estado bloque 2b (HTTP/2 y WebSocket en el interceptor, hecho):** el MITM anuncia ALPN `h2` y `http/1.1` al guest y a upstream; cada lado negocia por su cuenta y se convierte entre versiones (Host/`:authority`, cabeceras hop-by-hop). Las peticiones h2 del guest se multiplexan por un `SendRequest` clonado. Los upgrades HTTP/1.1 (WebSocket) con 101 se empalman byte a byte y la conexión ascendente no se reutiliza. El swap de sentinelas se hace igual en h1 y h2. Probado (`cargo test -p msksd interceptor`, 11 tests): h2 del guest contra upstream h1 (la sonda), h1 de siempre, y un WebSocket con cabecera sustituida y eco tras el 101. clippy limpio. No probado: upstream h2 real, WebSocket sobre TLS, WebSocket sobre h2 (CONNECT extendido: no soportado, los clientes caen a h1), gRPC, tráfico real. Además `e2e image_import_by_url` (import local y por URL contra `msksd`, sha256 malo y bueno, sin restos en `incoming`) pasa.

**Estado bloque 2c (traducción OpenAI↔Messages y `rpm`, hecho):** `crates/msksd/src/llm_xlate.rs`: una petición en la forma contraria a la de la entrada se traduce (texto, system, imágenes data-URL/URL, tools y resultados de tool, stop, temperatura, top_p, max_tokens por defecto 4096, usage, errores) y la respuesta vuelve en la forma del guest, también en streaming SSE (conversor incremental con buffer; texto y tool calls). `/v1/embeddings` sobre una entrada Anthropic da 400. `rpm` por entrada (clave `rpm` en el dict o en `params`): ventana de 60 s, 429 `rate_limit_error` al pasarse. Probado: 14 tests (`cargo test -p msksd llm`): conversión de peticiones y respuestas en los dos sentidos, SSE troceado a media línea en los dos sentidos, y de extremo a extremo contra un upstream local (OpenAI→Anthropic con x-api-key y max_tokens, Anthropic→OpenAI en streaming, rpm); clippy limpio. No probado: proveedores reales, audio/archivos/logprobs/`n>1` (no soportados), `thinking` de Anthropic, `cache_control`, errores a mitad de stream.

**Estado bloque 2d (egress, hecho en parte):** (1) En modos gated la tabla nft de cada workspace tiene una regla explícita `meta l4proto != tcp drop` tras las reglas de IP explícitas y antes de los sets de consentimiento: UDP e ICMP no pasan aunque la IP esté pinada (el consentimiento cubre TCP). (2) `retract` (DNS compartido en interactive) ahora también borra los pines por puerto de `allows_port` (se recuerdan en `Names::pinned`). (3) Reglas HTTP: `MSKSD_HTTP_ALLOW` además de `MSKSD_HTTP_DENY`; ambas aceptan `<id de workspace>@<regla>` para acotarlas a un workspace; para un host con alguna regla allow relevante solo pasan las peticiones que cumplan una (403 «no HTTP allow rule matches»); la deny gana siempre. (4) Registro estructurado de cada decisión HTTP del interceptor: evento `tracing` con target `msksd::decision` y campos `ws`, `host`, `port`, `method`, `path`, `verdict` y `rule` (`egress-policy`, `http-deny: …`, `http-allow: …`, `default`). Probado: tests de `nft` (orden de la regla), `Pins` con `nft` falso (retract de puertos), reglas allow/deny y su alcance por workspace contra un upstream local; clippy limpio. No probado: nft real. Diferido: regla de localhost por puerto (guest→servicio del host: exige DNAT a 127.0.0.1 con `route_localnet`, a decidir), reenvío de la auditoría al registrarse un decider (no se pudo cotejar con el original: `reference/msks-python` no está en esta microvm), registro de decisiones del tráfico no HTTP.

**Estado bloque 2e (hecho en parte):** (1) Puente `-L`: el demonio escucha en el host y marca la IP del guest en la tap (loopback = IP del guest); sin NIC queda `failed`. (2) Import de root con backing distinto: `qemu-img rebase` (seguro si existe el backing antiguo, `-u` si no). (3) GUI: pestaña `Console` (websocket de la consola, `term::Screen` sin cursor addressing; para pantalla completa, `msks ssh`). Probado: tests de `proxies`, e2e del rebase, 34 tests de la GUI, clippy limpio. No probado: `-L` con tap real, paso `real5` (nunca ejecutado), la pestaña en una ventana real. Diferido: `virtiofsd-as` (necesita root/setuid; el original lo trae en `hostsetup/helper.py`), pines y sesiones de `msks ssh`, regla de localhost por puerto, reenvío de auditoría. Nota tras clonar el original (`reference/msks-python` ya está de nuevo): el original solo descarta UDP/443 (QUIC) mientras está armado (`net/nft.py`), no todo lo no TCP; corregido tras leerlo: el original encola todo flujo NEW (TCP y UDP) y los pines no distinguen protocolo, así que se quitó nuestra regla `meta l4proto != tcp drop` (era una desviación de 2d). Tests de `msks-net` OK (42). Repetir `scripts/real-vm-test.sh` sobre el último hash (con `real5` y `-L`).

**Estado bloque 2f (diferidos cotejados con el original, ya clonado):** (1) `msks ssh`: registros de sesión por usuario (`crates/msks/src/sshsessions.rs`, formato y TTL del original #858: `<state>/sessions/<ws>/<pid>.json`, latido 5 s, caducan a 15 s), solo para shells interactivos; marcador `»N` en la lista del TUI; aviso único de «re-pin» al rotar el known_hosts por `seed_epoch`. Los pines (known_hosts por workspace con rotación) ya estaban. (2) Reenvío de auditoría: al registrarse un decider el demonio reenvía los últimos 100 eventos `secret.*` del workspace (`events.rs`, `audit_frame` como el original). (3) `virtiofsd-as`: crate `virtiofsd-as` (puerto del `.c` del original: valida, suelta privilegios, un solo fd, `--print-target`) y el carril del demonio en `fsproc.rs` (resolución del helper, sonda de coherencia con el virtiofsd resuelto, `helper <uid> --fd N -- …`, squash al uid del dueño, rechazo por dueño muerto); `plan_mounts` admite otros dueños si el helper está instalado; `msksd setup` lo instala setuid (`root:msksd 4750` en `/usr/local/libexec/msks/virtiofsd-as`) si está junto al binario y `--uninstall` lo quita. Probado: refusal paths del helper (como no-root), argv y carril con helper falso, coherencia/dueño muerto, tests de setup, 49 de msksd. NO probado: el camino privilegiado del helper (exige setuid root), un virtiofsd real como otro uid, parada de shares de otro dueño (el demonio no puede señalarlos: mueren por PDEATHSIG/al cerrarse el socket). (4) «Regla de localhost por puerto»: no existe en el original (la vía es `host.msks` = gateway + proxies `-R`); descartada. Diferido: ruta del helper compilada (`VIRTIOFSD_PATH` en build; por defecto `/usr/libexec/virtiofsd`), NixOS (módulo para el helper), sesiones en la GUI. Repetir `scripts/real-vm-test.sh` sobre el último hash; un paso con root real para el helper sería lo siguiente.

**Estado bloque 2g (resto de diferidos viables sin root):** (1) Recarga en caliente por SIGHUP de las reglas HTTP (`MSKSD_HTTP_DENY/ALLOW/HEADERS`): `Interceptor::set_http_rules`; las peticiones en vuelo acaban con las reglas con que empezaron. (2) Inyección de cabecera por servicio (extensión sbx, `MSKSD_HTTP_HEADERS`, `[<ws>@]<host glob> <Nombre>: <valor>`): se pone tras el veredicto de política, así una petición denegada nunca la lleva; la credencial vive en la config del demonio, no en el guest. (3) Arreglo de fondo: antes, con TLS, las reglas HTTP solo actuaban si un placeholder cubría el nombre (si no, se empalmaba sin abrir). Ahora cualquier regla que nombre el host (en el alcance del workspace) abre TLS, y un workspace con reglas en alcance se arma. (4) `msksd setup` en Fedora escribe `/etc/profile.d/msks-sbin.sh` (PATH con /usr/sbin y /sbin, como el original). CA persistente: ya lo era (`load_ca` en disco); la CA de la sonda sigue siendo efímera por diseño. Probado: tests de interceptor (16, más el de arranque de reglas), host/setup, 54 de msksd, clippy limpio. No probado: TLS real de un guest con reglas sin placeholder (solo `rules_cover` y la ruta HTTP en claro), nft real. Diferido: reglas por distro más allá de paquetes y PATH (módulo NixOS, `kernel-16k` de Asahi), reglas HTTP para tráfico no HTTP.

**Estado bloque 2h (diferidos de 2f/2g):** (1) Sesiones de `msks ssh` en la GUI: la pestaña Workspaces muestra `»N` junto al estado (mismos registros que el TUI, `sshsessions::count`); test con un registro real en un directorio temporal. (2) Módulo NixOS del helper: `dist/nixos/virtiofsd-as.nix` (compila el crate `virtiofsd-as` con `VIRTIOFSD_PATH` = store path de `pkgs.virtiofsd`) y la opción `services.msksd.virtiofsdAs` en `module.nix` (instala `security.wrappers.msks-virtiofsd-as`, `root:msksd`, setuid, y apunta `msksd.yaml` —`virtiofsd` y `virtiofsd_as`— a ese virtiofsd y al wrapper). NO probado: sin toolchain Nix, ni `nix-instantiate` ni build; escrito cotejando `nix/module/shares.nix` y `nix/virtiofsd-as.nix` del original. Sigue diferido: `kernel-16k` de Asahi (solo aplica a un doctor por kernel que no tenemos; no viable de comprobar aquí).

**Integración tras el PR #7 (Lukeblanes) y arreglo de `msks rsync`:** rebase sobre `origin/main`; se conservan las acciones de imágenes de Lukeblanes (filas por `ref`) y se descartan mis acciones duplicadas (no compiladas). Mi consola (`Console`) convive con su página de imágenes. Probado: `cargo test -p msks --features gui --bins` 39 OK; clippy limpio. `msks rsync`: el `-e` de rsync agrupa por comillas pero sin escapes, así que el `'…'\''…'` anidado dejaba una comilla suelta en el ProxyCommand; ahora las palabras de shell usan comillas dobles y la opción se envuelve aparte para rsync (test que parte la cadena como rsync y luego con `sh`, con una ruta con espacios). No probado: rsync real (lo hace `real-vm-test.sh`).

**Rendimiento (línea base, prueba real sobre 1d14391, Alpine mínimo, 256 MiB, 1 vCPU):** arranque hasta consola 0,68–0,75 s (llamada `start` 0,17–0,24 s); RSS en reposo: cloud-hypervisor 76–78 MiB, msksd 28 MiB; parada por botón ACPI ≈2,1 s (la espera es del init de busybox, no del demonio). Balloon con free page reporting (`MSKSD_BALLOON=true`, apagado por defecto): tras tocar y liberar 128 MiB en el guest, el RSS de cloud-hypervisor pasa de 204 MiB a 80 MiB en menos de 20 s en 3 de 3 ejecuciones; sin balloon se queda en 202–204 MiB. En reposo la diferencia (2 MiB) es ruido. No medido: coste de CPU del reporte con cargas largas, otros kernels de guest. Activarlo por defecto: pendiente de la decisión del usuario.

## Fase 12: guests ligeros y rápidos (decidido por el usuario, 11/12)

Objetivo: VMs con poco consumo de base y arranque lo más rápido posible; después, imágenes tipo Docker (qué desplegar) con Claude Code, docker y herramientas. Balloon activado por defecto (`MSKSD_BALLOON=false` lo apaga), aprobado por el usuario.

Lista, en orden (marcar al cerrar cada punto):
1. [x] Medir línea base (arranque, RSS, parada) y balloon con carga. Hecho en 1d14391/4ba204b.
2. [x] Balloon por defecto.
3. [x] (medido en 848ee0f, 256 MiB, 1 vCPU, balloon; imagen `base` Alpine) import 2,62 s (50 MiB); start 0,18 s; ssh listo 1,39 s; parada 0,19 s; guest usado 27 MiB (disponible 183); rootfs 118 MiB (50 usados); RSS cloud-hypervisor 114 MiB (el guest mínimo de real-vm-test: 78: el initramfs, los módulos y la page cache del arranque; se mide `settled` tras 20 s), msksd 29. Pendiente de medir/comprobar. Antes: guest mínimo (init busybox propio y `images/base`): init sin esperas (la parada tarda ≈2,1 s por el init de busybox), imagen `base` mínima (Alpine) que cumple el contrato del original. Medir con `PERF`.
4. [x] (medido en b9f80cb, 256 MiB/1 vCPU, 3 pasadas; D 2) arranque a consola: defecto 0,68 s; `quiet loglevel=0` 0,26–0,28 s; los extras de D (`tsc=reliable no_timer_check noreplace-smp 8250.nr_uarts=1 random.trust_cpu=on`) no aportan. Parada: 2,1 s con `poweroff`; 0,13–0,16 s con `sync; remount ro; poweroff -f`. RSS sin cambio (76–80 MiB). **Decisión posterior del usuario: `quiet loglevel=0` se retira por completo** (no mejora «ssh listo»; ver abajo), también de `CMDLINE_DEFAULT`; queda solo la parada rápida en `images/common/etc/acpi/power.sh`; el `default_cmdline()` del demonio no cambia. Kernel: línea de comandos de arranque más corta (sin consola gráfica, `quiet`, `8250.nr_uarts`, etc.) y medir.
5. [x] (ejecutado con Docker por coordinación: `base` y `dev` construyen e importan) Constructor de imágenes (`scripts/build-image.sh` + recetas `images/<nombre>/`): rootfs desde Alpine → ext4 (`mke2fs -d`) → archivo con `image.json`; importable con `msks image import`.
6. [x] (medido en 848ee0f: import 40,6 s con ruzstd (334 MiB), start 0,17, ssh 1,43 s, parada 0,15, RSS 115 MiB, rootfs 1279 MiB (1015 usados); git grep rg curl jq node npm docker claude gcc make python3 bash EXISTEN. dockerd arranca y claude 2.1.341 ejecuta (d8ba005; a 256 MiB hacía falta `vm.overcommit_memory=1`, Bun abortaba en `__vm_enough_memory`), PASS a 256/384/512/1024 MiB; RSS ch tras dockerd ≈ toda la RAM del guest (263/391/519) y no baja, causa sin demostrar; `real-image-test.sh` dev lo prueba desde f1ca524) Imagen `dev`: git, grep, curl, Node, Docker, Claude Code. Pruebas: tamaño, arranque, RSS.
7. [x] (medido en a75a7c0; carga débil) 300 ficheros C x2 con gcc secuencial, 1 vCPU: 14 s, RSS ch 187 MiB (512) / 237 (256), usado en el guest ≈30 MiB: no ejercita el balloon (gcc secuencial pide poca memoria). Tras dockerd: RSS 518 (512 MiB) con 358 de page cache; parado + drop_caches + 20 s → 186; a 256: 263 → 237. Idea sin activar: vaciar page cache limpia del guest en reposo. Pendiente, con carga real: build paralelo o con linker pesado. Medición con carga real (compilación) con balloon.
8. [x] (por nombre de fichero, sin comparar casos ni ejecutar el Python) Paridad con los tests del original: mapa por áreas en `docs/parity.md`.
Se necesita prueba real (KVM) en 3, 4, 6 y 7: las lanza el usuario/coordinación con el hash que indique la mesa.

**Pruebas en contenedor (coordinación, Docker, sin KVM propio salvo donde se dice; 12/2026):**
- Comprobado: `scripts/container-distro-test.sh fedora` (Fedora 45: build, tests por crate, `msksd setup --root` deja `/etc/profile.d/msks-sbin.sh`, `doctor` con pistas de `dnf`): PASS. `container-distro-test.sh nix`: el módulo NixOS evalúa y `virtiofsd-as` se construye con Nix (`NIX_BUILD=1`): PASS (tras unir `users.users` en un solo attrset). `container-helper-test.sh` (virtiofsd-as setuid `root:msksd 4750` como root, con un virtiofsd falso en Python): uid/gid/sin grupos suplementarios, capacidades a 0, `no_new_privs`, solo los fds 0–3, entorno limpio, argv, rechazos (fd <3, no socket, uid no numérico/con signo/fuera de rango, argv vacío, fd cerrado) y una cuenta fuera del grupo `msksd` recibe «permission denied»; sin fugas. `real-vm-test.sh`: virtiofsd 1.13.2 de trixie instalado, sha256 `477d185c64d266e94cebb0662242e0553fe1756db27a4c28b82d8e365b9efc7b` (pin `VIRTIOFSD_SHA256`).
- Carga de memoria (punto 7, dev, 3 `gcc -O2` en paralelo, 1 vCPU): a 512 MiB y a 256 MiB el kernel del guest mata un gcc por OOM (MemAvailable mínimo 7/469 y 2/217 MiB). El balloon no evita eso: el límite es la RAM del guest. Hacen falta ≥1 GiB para esa carga o menos paralelismo.
- Virtiofs en el guest: probado en KVM sobre dfc0cee (PASA; ver «Decisiones resueltas», punto 1). No comprobado: `virtiofsd-as` en un host real con cloud-hypervisor, NixOS real, la pasada de arranque de `image check`.

**Pasada de arranque de `image check` (coordinación, KVM, sobre 22702b2):** `IMAGE_ARCHIVE=<archivo> scripts/real-image-test.sh archive` con `alpine-base:3.22`: PASS (import 0,93 s, ssh listo 1,42 s; deduce name:version del import). `real-image-test.sh base`: PASS. `msks image check` sigue sin arrancar por sí mismo (solo formato); la pasada de arranque es ese script. Cliente en 22702b2: `create` sin clave se niega (como el original), `--pubkey`/`--user-data`, `--initrd`, `pubkey_file`/`cache_dir`/`expected_image`.

**Imagen NixOS (`images/nixos/`, Luke, 13/12):** `nix-build images/nixos` (Nix con KVM, sin Docker) da `workspace-nixos-base-26.11.tar.zst` (479 MiB; rootfs con el cierre del sistema, la base de datos del store y nixpkgs como canal). systemd; `msks-guestd` como unidad (sin reinicio en un rebuild, `KillMode=process`), `images/common/etc/msks/seed.sh` como unidad `msks-seed` (proveedor `script`), usuario `msks` 1000, `/home` por etiqueta, networkd+DHCP, resolved, sshd solo claves, zram, mismos módulos que Alpine, raíz que crece al tamaño del overlay. `/etc/nixos/configuration.nix` importa el módulo de la imagen: `sudo nixos-rebuild switch` dentro del workspace funciona y la cmdline arranca el perfil del sistema, así que el rebuild sobrevive a stop/start (el kernel sigue siendo el de la imagen). `msks-guestd`: el PATH de los comandos añade `/run/wrappers/bin` y `/run/current-system/sw/bin` (inexistentes, y por tanto inocuos, en Alpine). Probado en KVM en nixos-mf con el demonio en b3c8cb7: import 6 s, agente listo ~4 s tras `start`, arranque 5,9 s (`systemd-analyze`; initrd 2,7), `is-system-running` = running sin unidades fallidas, `exec` (usuario por defecto `msks`, `-u root`, `-t`), `ssh`, `cp`, sudo, claves por arranque, hostname, DHCP/DNS/HTTPS, `nixos-rebuild switch` con un paquete añadido (12 s) y stop/start. No probado: aarch64, `idle-reclaim` (no lo lleva), shims de herramientas del host, memoria/RSS.

**Imagen `nixos-dev` (Luke, 13/12):** `nix-build images/nixos --arg dev true` da `workspace-nixos-dev-26.11.tar.zst` (663 MiB): la `nixos-base` más `images/nixos/dev.nix`, que se copia a `/etc/nixos/msks-dev.nix` y el `configuration.nix` lo importa (un rebuild lo conserva). Lleva Claude Code de nixpkgs (no libre, permitido solo por nombre con `allowUnfreePredicate`, también en los rebuilds del guest), gh, ripgrep, curl, jq, less, nano, strace, gcc, make, pkg-config y `/etc/msks/agent` = `claude`. Sin Docker (a diferencia de la `dev` de Alpine). La `nixos-base` no cambia (mismo `.drv`). Probado en KVM en nixos-mf (demonio 17c176f): import, workspace con `user: luke`, `claude --version` = 2.1.300 como `luke` y como root, `gh`/`rg` en el PATH, `is-system-running` = running; `sudo nixos-rebuild switch` (con la caché de Nix por un proxy `-R`, el egress cerrado no deja llegar a cache.nixos.org) sigue con Claude y el fichero del agente. No probado: `msks agent` en una terminal real.

**Imagen NixOS: CA del interceptor (Luke, 13/12):** el seed escribe la CA en `/etc/msks/` y un `/etc/profile.d/msks-interceptor-ca.sh` que NixOS no lee, así que HTTPS a través del cambio de placeholder fallaba ("unable to get local issuer"). `module.nix` la añade al bundle del sistema (`security.pki.certificateFiles`, ruta impura leída en el rebuild; vale desde el primer `nixos-rebuild switch` del workspace). Probado en KVM en nixos-mf (demonio en b3c8cb7): placeholder para `forgejo.lan` → el invitado acepta el certificado del interceptor, evento `secret.swap`, respuesta del upstream.

## Producto final comparable a sbx (12/2026)

Tabla completa en `docs/sbx-parity.md`. Hecho en esta ronda (todo con tests unitarios/e2e contra `fake-ch`; **nada probado en KVM**):
- `msks policy` (reglas HTTP en caliente, `check`, `log`), `exec`, `cp`, `prune`, `run <agente>` (+`--clone`, centinelas por workspace desde `ANTHROPIC_API_KEY`/`OPENAI_API_KEY`/`GH_TOKEN`/`GEMINI_API_KEY`, caché 0600 en `~/.config/msks/sentinels.json`), `df`, `secret set <servicio>`, `completion <shell>`.
- `MSKSD_VIRTIOFSD_SANDBOX` (`namespace|chroot|none`): virtiofs sin `CAP_SYS_ADMIN`. `real-vm-test.sh` usa `chroot` por defecto (`REAL_VM_VIRTIOFS_SANDBOX=namespace` conserva el modo anterior). Sin probar en KVM.
- Empaquetado: `packaging/install.sh`, `build-deb.sh`, `msks.spec`, `nix/package.nix`; perfiles `release` (thin LTO) y `dist` (fat LTO, sin compilar). Cifras release: `msks` 7,1 MiB, `msksd` 15,3 MiB, `virtiofsd-as` 0,3 MiB, `.deb` 6,3 MiB.
- `scripts/py-api-adapter/`: la suite de API del original contra `msksd` (sin ejecutar).
- `images/dev` con gh, pip, uv, tmux, unzip, file, procps (sin construir).

**Cifras reales (KVM, copias `git archive` del coordinador, 12/2026):**
- `real-vm-test.sh` sobre 543872f (virtiofs con `chroot`, sin `CAP_SYS_ADMIN`): PASS completo, virtiofs incluido (virtiofsd 1.13.2 de trixie, sha256 `477d185c…efc7b`, ya fijado por defecto). PERF: start-call 0,20 s, guest-up 0,72 s, RSS cloud-hypervisor 78 MiB, msksd 28 MiB, parada limpia 2,13 s. Balloon: reposo 72 MiB, tocado 198 MiB, 20 s tras liberar 74 MiB. La variante `namespace` no se lanzó (se descartó `CAP_SYS_ADMIN`).
- `alpine-dev` (1779a96): build OK, 358 MiB `.tar.zst`, rootfs 1445 MiB, kernel 6.12.121-0-virt. RSS CH parado + dropcaches 247 MiB; compilación 300 ficheros ×2 (1 vCPU) 14,55 s; guest en reposo `used`=36 MiB. ssh-ready 3,53 s en la primera pasada y 1,45 s con `balloon=false` (ruido o zram en segundo plano: el zram arranca ahora 10 s después del boot, 3dba9f3; falta repetir 3 pasadas).
- Carga hambrienta (3 `gcc -O2`, guest 256 MiB, 1 vCPU): sin zram, gcc2 rc=1 (OOM del guest, MemAvailable mín 17 MiB, 40,97 s); con zram rc=0 los tres, mín 10 MiB, 54,7 s; igual con `MSKSD_BALLOON=false`: el balloon no es la causa. RSS tras balloon asentado 217 MiB. Falta confirmar `/proc/swaps` y `dmesg` (el test ya los imprime) y arreglado el enlace del test (un solo `main`).
- `parity-run.sh`: pass=69, FAIL=0, missing=0, n/a=22, out-of-scope=62.
- `py-api-adapter/run.sh`: falló al instalar las dependencias (el original exige Python ≥3.14; la imagen traía 3.11); ahora usa `uv` + Python 3.14 (3dba9f3), sin ejecutar.
- Dependencias: `cargo tree -d` solo muestra versiones duplicadas que arrastra `age` (rand 0.8/0.9, base64 0.21/0.22, getrandom, digest…) y rustix/linux-raw-sys; no hay recorte barato. `tokio` con `full` solo añade `parking_lot`; no compensa tocarlo. Binario release (7,1/15,3 MiB) sin cambio.

**Diferido:** snapshot/restore de cloud-hypervisor (necesita spike en KVM; el disco no puede cambiar entre snapshot y restauración); `template save`/`port` como alias; `mcp`/`skills`/`kit`/`env`.
**Sin probar:** `install.sh`, `.deb` (postinst/prerm), rpm, Nix, perfil `dist`, `msks run` en un guest real, adaptador de Python, build de `dev`.

## Resultados medidos por coordinación sobre 77fd666 (12/2026)

- Adaptador py-api (suite del original contra msksd+fake-ch): 124 ok / 154 fallos (test_api 62/114, clone 8/16, proxy 10/7, egress 12/17, forward 20/0, console 12/0). Los 154 están clasificados N/A (estado interno de Python) salvo la decisión del proxy `-L` (`failed` vs `listening`); la única divergencia real hallada (allowlist inválida en create) está arreglada.
- zram: ssh-ready 1,41/1,43/1,47 s; 3 `gcc -O2` en 256 MiB rc=0, 0 OOM, `/dev/zram0` 111500 KiB, 54,6 s.
- `.deb` (release, 6,3 MiB) en debian:12-slim: instala, `sysctl` presente; `setup` sin privilegios falla en `sysctl --load` con mensaje claro (esperado); remove/postrm limpio. Sin probar: systemd real.
- Spike de snapshot (CH v54, KVM, Alpine 256 MiB, 1 vCPU): PASS. cold-boot 0,60 s, snapshot 0,07 s, dir 257 MiB (≈ RAM), restore-to-running 0,09 s, restore-to-tick 2,03 s (limitado por el sleep 1 del guest); uptime continuó. Restore ≈ 7x más rápido. El script tenía 4 fallos (redirección awk, `image_type=raw`, grep casando la cmdline, init con comillas): corregidos.

- Suspend/resume (403c06d): implementado (`msks suspend`, `start` reanuda, `--cold`), probado solo con fake-ch. Primera pasada real (coordinación): `cold-ssh-ready-s=1.10`; la fase real6 falló por un bug del test (el `sleep` en segundo plano retenía el stdio de ssh), arreglado en 5957546, a relanzar. Pendiente de medir: suspend-s, resume-ssh-ready-s, tamaño del snapshot, desfase del reloj del guest.
- Instalación: `install.sh`, `.deb`, rpm y el módulo NixOS instalan cliente `msks` + `msksd` + `virtiofsd-as`; `msksd setup` (postinst/%post) crea la unidad systemd y la arranca. El módulo NixOS ahora pone el paquete en el PATH (4c80115).

- Suspend/resume medido en KVM (coordinación, 5957546, Alpine 256 MiB): PASS con estado en memoria intacto (fichero en /run, proceso vivo, uptime). cold-ssh-ready 1,05 s; suspend 0,85 s (snapshot 53 MiB tras sparse, de 256); resume-call 0,16 s; resume-ssh-ready 0,46 s (2,3x más rápido que frío); graceful-stop 2,16 s. Desfase del reloj del guest tras 5 s suspendida: 6 s (atrasado el tiempo suspendido).
- Tras eso (sin medir en KVM): reloj: tras un resume el daemon marca `GET /workspaces/{id}/clock-synced` → `stale`; el primer `msks ssh/exec/run` pone la hora por ssh (`date -s @epoch`, root o sudo -n) y hace `POST …/clock-synced`. `msks stop --suspend` (y `MSKSD_SUSPEND_ON_STOP=true`, por defecto off, con vuelta a parada limpia si falla; no con mounts). `msks suspend --trim` / `stop --suspend --trim`: `drop_caches` por ssh + 3 s para que el free-page-reporting devuelva páginas antes del snapshot; a medir con la fase real6 (`suspend-trim-s` y `snapshot_mib` frente al normal).
- real6 sobre 3ce8ab4 en KVM (coordinación): PASS. cold-ssh-ready 1,08 s; suspend 0,90 s (snapshot 53 MiB); resume-call 0,16 s; resume-ssh-ready 0,60 s (el ssh del ajuste de reloj suma ~0,14 s); desfase del reloj 6 s → 1 s tras el fix. `--trim`: suspend 4,03 s y snapshot 53 MiB igual → sin efecto medido; sigue off por defecto y no se recomienda.
- 355f848: shares resueltos/comprobados como el dueño (`virtiofsd-as --realpath`), para homes 0700; hay que reinstalar el helper con `msksd setup`. Sin probar con otro uid real. Identidad ssh por defecto, subida de imágenes y reinicio condicional en `setup` (b2e6971) y espera del socket tras un restart (513a298) siguen pendientes de reprueba en el Fedora del usuario.

## Estado tras la instalación real en el Fedora del usuario (12/2026)

Coordinación: `real-vm-test.sh` PASS sobre fccc8a6 (rc=0): arranque 0,68 s, ssh 1,04 s, msksd 29 MiB, suspend 0,86 s / snapshot 53 MiB, resume-ssh 0,59 s, parada 2,17 s. Lo que sigue salió de instalar, usar y desinstalar a mano en el Fedora del usuario (sin KVM aquí; solo lo marcado «comprobado» se vio ejecutar).

- **Socket sin relogin (39fd4e7).** Causa: el kernel comprueba los grupos de la *sesión* para entrar en `/run/msks` (0750), que solo se refrescan al iniciar sesión (de ahí `newgrp`/reinicio). Ahora `/run/msks` es 0755 y el socket 0666; el demonio autoriza por el uid del par con `getgrouplist` (cuenta del sistema, en cada petición). Un no miembro recibe 401 «not in the `msks` group … applies at once». `setup` solo añade a `msks` (el grupo `kvm` es de la cuenta `msksd`, su unidad ya lo trae); `doctor` mira la base de cuentas, no la sesión; `/dev/kvm` ilegible para el usuario pasa de error a aviso. *Comprobado:* e2e 36 ok; en el Fedora, tras `setup`, `msks image ls` respondió sin abrir sesión nueva. *Compromiso:* cualquier usuario local puede conectar al socket; sin grupo ni token no consigue nada.
- **`setup --uninstall` (fccc8a6).** Quita todo lo que añade `setup`: para el servicio (y con él las VMs), tablas nft `msks-*`, taps, unidad, sysctl, módulos, helper, PATH de Fedora, zona/política firewalld, `/usr/local/bin/{msks,msksd}`, cloud-hypervisor solo si coincide con el sha256 pineado, `/var/lib/msksd`, `/etc/msks`, cuenta `msksd` y grupo `msks`. Pide escribir `yes` (`-y`, `--dry-run`, `--keep-data`). No deshace: paquetes de dnf/apt, `ip_forward` hasta el reinicio, `~/.config/msks`. Binarios en `/usr/bin` se dejan al gestor de paquetes. *Comprobado:* test del plan y `--dry-run`; **la ejecución real no se ha lanzado** (el usuario desinstaló a mano con una versión anterior). `setup` además espera hasta 10 s al socket (el primer `doctor` tras instalar daba «not a socket»).
- **firewalld (96eab69).** Hallazgo en Fedora Workstation: la zona por defecto descarta DHCP (udp 67) en el tap, el guest arranca sin IP y `msks ssh` da «could not reach 172.31.x.x:22 within 15s». *Comprobado:* con el tap en `trusted` entró; tras `setup` con la zona `msks` (`msks-+`; abre udp 67/53, tcp 53/853/8643/8644/8770) y la política `msks-egress`, `msks ssh` entra. *Sin comprobar:* que `firewall-cmd --get-zone-of-interface` diga `no zone` aunque el ssh funcione (¿no informa de comodines o pasa por otra vía?), la salida a internet del guest y que el resto de puertos del host sigan cerrados. Pedido al usuario: `--get-active-zones`, `--zone=msks --list-all`, `ping`/`apk update` en el guest. `doctor` marca error si hay `firewall-cmd` y falta la zona.
- Sobre commits anteriores a la reinstalación (sin reprueba propia de mi parte): shares bajo un home 0700 resueltos como el dueño (355f848) y sin lista permitida por defecto (f88bde6); ssh elige la identidad cuya mitad pública coincide con la del workspace (b6107fc); el cliente espera hasta 15 s si la unidad está activándose (226137c); el helper setuid se prefiere al normal (e457baf); `install` compila siempre los tres binarios y rechaza los más viejos que las fuentes (d678101).

**Mejoras y huecos nuevos (no hechos):**
- `image ls` sale vacío tras instalar: no hay imágenes publicadas y hay que construirlas con Docker (`scripts/build-image.sh base`). Falta un `msks image pull` / releases con sha256 para que funcione «de una».
- `msks console` solo muestra lo que sale mientras está conectada, no el arranque ya pasado: inútil para diagnosticar un guest sin red. Guardar un búfer del serial (o un `vmm.log`/`console.log` accesible con `msks logs`) lo habría ahorrado.
- Otros cortafuegos con el mismo fallo que firewalld, sin tratar: `ufw` (Ubuntu/Debian con `ufw enable` descarta el DHCP del tap) y `nftables.service` con política `drop`. `doctor` debería detectarlos; `setup` pedir permiso antes de tocar sus reglas.
- `msks uninstall` como alias de `msksd setup --uninstall` (el usuario preguntó por él).
- `KillMode` de la unidad (VMs que sobrevivan a un restart): sigue sin decidir; requiere OK del usuario.

**Hecho después (cbef7f7…651c715):**
- `msks image pull [name[:ver]] [--catalog URL] [--list]`: el daemon baja `images.json` (release `latest` de `marcpp97/msks_rs`, o `MSKSD_IMAGE_CATALOG`) y comprueba el sha256. `scripts/publish-images.sh` lo genera; el dueño sube la release con `gh`. *Sin comprobar contra GitHub* (no hay release).
- Consola: el daemon bombea el serial desde antes del boot a `console.log` (256 KiB) y lo sirve en `con.sock` (varios clientes, repite 64 KiB). Los tres scripts de KVM pasan de `console.sock` a `con.sock`. *Sin comprobar en KVM real.*
- `doctor`: filas `ufw` y `nftables` (aviso; la de nftables lee `/etc/nftables.conf` o `/etc/sysconfig/nftables.conf` y busca `policy drop` en una cadena `hook input`; no ve el ruleset vivo, que necesita root).
- `msks uninstall` = `msksd setup --uninstall` vía sudo (comprobado solo con `--dry-run`).
- Autocompletado bash dinámico (`msks __names`): `stop/suspend/console/ssh/exec` solo activos, `start/resume` solo parados; `setup` lo instala. zsh/fish solo estático. Comprobado con stub y e2e; sin probar en el Fedora.
- `msks logs <ws> [-n N]` (`GET /workspaces/{id}/logs`): el `console.log` guardado, también con el guest parado. Test e2e.
- Completado bash también para referencias de imagen (`image info|default|rename`), nombres de secreto (`secret revoke|rm|renew --name`) y `--workspace`. Comprobado con stub y e2e.
- Salida de terminal (1a99095): círculo de color por estado, `ls` e `info` compactos; con tubería, `--json` o `NO_COLOR` no cambia nada.
- `docs/images.md`: sección de `image pull`. `create` sin imagen por defecto sugiere `msks image pull`; `setup` e `install.sh` terminan con «msks image pull, msks create w1».

**Huecos de producto (revisión, sin root/KVM):**
- *Cerrado:* primera ejecución sin pistas (ahora hay pista tras `setup`, en `image ls` vacío y en `create`); diagnóstico del arranque (`msks logs`); cortafuegos ufw/nftables avisados.
- *Depende del dueño:* publicar la release `latest` con `images.json` y los `.tar.zst` (sin ella `image pull` da 404 y no hay «de una»); publicar binarios precompilados (tarball) para no compilar: `packaging/install.sh` ya los usa si hay `bin/`; un `curl | sh` de una línea necesita esa release.
- *Propuesta, necesita su OK (cambia el comportamiento por defecto):* que `msks create`/`run` sin imagen haga `image pull` solo (con aviso en stderr). Hoy solo sugiere la orden.
- *Necesita PC del usuario:* `setup --uninstall` real, política firewalld con salida a internet, `ufw`/Ubuntu, completado en Fedora, `image pull` contra la release real.
- *Hecho después (4fb4a75):* `msks logs -f` (sondea cada 0,5 s y pinta lo nuevo; el daemon recorta la cabeza del fichero, por eso se busca la cola vieja en la nueva); `image ls` y `proxy ls` compactos en terminal; completado dinámico para zsh y fish (**escrito, sin probar: no hay zsh ni fish aquí**; solo se comprueba el texto generado); README y `docs/usage.md` al día.
- *Sigue sin hacer:* compactar otros listados (`token ls`, `policy`, `secret ls`); `setup` no instala los completados de zsh/fish; `create`/`run` con `image pull` automático espera el OK del usuario.

**Requiere el PC del usuario (no hecho aquí):** ejecutar `setup --uninstall` real; probar la política firewalld con la salida a internet del guest; reprobar `msks run shell`; `ufw`/Ubuntu; rpm/Fedora Server.

## Fase 13: agente en el guest por vsock, sin ssh (decidido por el usuario, 13/12)

Decisión: el cliente deja de usar ssh. `msks shell/ssh`, `exec`, `agent`, `run`, la pestaña Terminal de la GUI y el ajuste de reloj pasan por un agente dentro del guest (`msks-guestd`) al que el demonio habla por vsock. Ventajas: sin `sshd`, sin claves ni `known_hosts`, sin esperar a la red (ssh listo ≈1,05 s en Alpine, ≈8 s en Debian: sin medir cuánto se gana), y funciona aunque el guest no tenga NIC.

Diseño:
- vsock de cloud-hypervisor: `"vsock": {"cid": 3, "socket": "<vm>/vsock.sock"}`. El host abre el socket unix, envía `CONNECT 1024\n` y recibe `OK <n>\n`; después es un flujo en bruto. El cid puede ser el mismo en todas las VMs (el socket es por VM).
- Protocolo (`crates/msks-agent-proto`): tramas `kind u8, len u32 BE, payload`. `Exec{argv, env, cwd, user, tty, rows, cols}`, `Stdin`, `Stdout`, `Stderr`, `Resize`, `Signal`, `Eof`, `Exit{code}`, `Error`, `SetTime`.
- Agente (`crates/msks-guestd`, binario estático musl en las imágenes, lanzado por el init): escucha en el puerto 1024, una conexión = un comando; pty o pipes; corre como root y baja al usuario pedido (`msks`).
- Demonio: websocket `/workspaces/{id}/exec` (como `console`/`forward`) que abre el vsock y puentea tramas; autorización por uid como el resto.
- Cliente: `msks shell`/`ssh`, `exec`, `agent`, `run` usan ese canal; `rsync`/`cp`/`home` y los reenvíos se hacen por tramas o `tar` sobre el mismo canal (a diseñar).
- Decisión del usuario (13/12): msks_rs no entra a los guests con ssh, ni siquiera en imágenes Debian: el agente va de base en todas las imágenes (las de Alpine y las Debian, que lo reciben por la semilla/imagen). La API del original (`/ssh-key`) sigue existiendo porque un test la fija, pero el cliente propio no la usa.

Estado (13/12, sin KVM): HECHO — `msks-agent-proto` (3 tests); `msks-guestd` (pty y pipes, baja a un usuario, SetTime; 5 tests con un socketpair); `vsock` en `vm_config` (cid 3, `<vm>/vsock.sock`) y `agent::connect` con el handshake `CONNECT` (2 tests); websocket `/workspaces/{id}/exec` en el demonio (tramas binarias sin tocar, 4501 si no hay agente); `fake-ch` imita el proxy vsock de CH y sirve cada conexión con el agente real; cliente `session.rs` (`msks ssh`, `exec`, `agent`, `run`, reloj tras resume y `--trim` ya no usan ssh; `-l`, `-t`, `-T`; reintenta 15 s solo si el workspace está `running`; los demás flags de ssh se rechazan con un mensaje); `msks rsync`/`cp` con `msks __rsh` como `-e` de rsync; se borró `sshpace.rs`, `Identity`, `ssh_argv`, `known_hosts` y el ajuste `MSKSC_SSH_RETRIES`/`ssh_options`; imágenes Alpine: agente estático en `/usr/sbin/msks-guestd` lanzado por `rc.sysinit`, módulos `vsock` y `vmw_vsock_virtio_transport`, sin `openssh-server` ni `sshd` en `base` y `dev`; `scripts/build-guestd.sh` (musl estático) lo llama `publish-images.sh`. Probado: `cargo test -p msks` (53 + 40 e2e, incluido `shell_runs_commands_through_the_guest_agent`: stopped → error, comando con código de salida, stdout/stderr, `-A` rechazado, `__rsh`), `-p msks-vmm` (37), `-p msks-guestd` (5), `-p msks-agent-proto` (3). SIN PROBAR: `AF_VSOCK` real (nunca ejecutado), la compilación musl (no hay el target aquí), el módulo de vsock del kernel de Alpine, rsync real (no hay `rsync` aquí), la pestaña Terminal de la GUI (lanza `msks ssh`, que ahora usa el agente), tty real con redimensionado. DIFERIDO: imágenes del original (Debian/cloud-init) sin agente (hay que inyectarlo con la semilla); `scripts/real-vm-test.sh` y `bench.sh`/`real-image-test.sh` miden «ssh listo» con sshd: el guest de `real5` necesita el agente y `real-vm-test` debe usar `msks ssh -l root`; `-L` de `real5` prueba el banner de sshd; `.cache/guestd/msks-guestd` debe existir antes de construir imágenes; `msks home/root import/export` siguen por la API (sin ssh).
Fase 13, scripts (13/12, adaptados, SIN EJECUTAR en KVM): `build-guestd.sh` compila por defecto en Docker (`rust:alpine`, musl nativo, usuario del host, caché en `.cache/guestd-build/`; `GUESTD_BUILD=local` usa el cargo del host) — comprobado aquí: binario estático de 685 KB que arranca. `real-vm-test.sh` lo llama antes del contenedor; `real5`/`real6` llevan `msks-guestd` y rsync (sin sshd), usuario `msks` uid 1000, ejercitan `msks ssh/exec/cp/rsync` (código de salida, stderr, stdin, `-w`, `-l root`) y `-L` contra un eco `tcpsvd` en el puerto 7003 (supone `tcpsvd` en el busybox de Alpine). `real-image-test.sh` usa `msks ssh imgtest -- …`. `bench.sh`: el cliente Rust va por el agente; ya no compara la misma imagen Debian con Python (sin agente; diferido).
Fase 13, sin openssh en el host (13/12): `identity.rs` genera la clave dedicada y deriva la pública con el crate `ssh-key` (ya no llama a `ssh-keygen`); fuera `ssh` de `doctor` y `setup`, y `openssh-client` de `.deb`/`.rpm`. Tests unitarios de msks (53) y msksd (73) pasan. Queda `rsync` (`msks rsync`/`cp`): propuesto sustituir `cp` por tar sobre el agente (sin rsync); pendiente de OK.
Fase 13, `msks cp` propio y fuera rsync (13/12, decisión del usuario): `msks-agent-proto::copy` (crate `tar`) empaqueta y desempaqueta; `msks-guestd --tar-put/--tar-get` hace el lado del guest como el usuario elegido (`user@ws:/ruta`), lanzado por un `Exec` normal; el cliente (`cp.rs`) transmite por el websocket `exec`. Reglas de `cp -r`: `/` final = contenidos, destino existente o con `/` = dentro, si no se renombra; `-L` sigue enlaces; `unpack_in` rechaza `..` y escapes por symlink (un guest hostil no escribe fuera). Quitados `msks rsync`, `__rsh`, `ssh.rs`, `rsync` de `doctor`/`setup`/paquetes/imágenes. Comprobado: 7 tests de proto, e2e (cp carpeta/archivo/contenidos/vuelta/error), 51 unitarios y 40 e2e de msks, 73 de msksd, y el binario musl real hace `--tar-get | --tar-put`. SIN PROBAR en KVM: cp por vsock real, permisos/propietario en un guest.
Agentes en modo automático por defecto (13/12, decisión del usuario): `sbx.rs` `launch` añade `--dangerously-skip-permissions` (claude), `--dangerously-bypass-approvals-and-sandbox` (codex), `--yolo` (gemini), `--allow-all-tools` (copilot); `MSKSC_AGENT_ASK=1` lo desactiva. Tests de sbx y e2e run/agent ok; sin probar en un guest.

Agentes como root en la VM (13/12, petición del usuario): `msks agent` y `msks run` entran con `-l root` y exportan `IS_SANDBOX=1` (Claude Code lo exige para su modo sin permisos como root); `MSKSC_AGENT_USER=msks` vuelve al usuario sin privilegios. `msks ssh` sigue como `msks`. Test unitario y e2e ok; sin probar en un guest (HOME `/root`, Claude vía `npm -g` en PATH global).

Usuario de login del workspace (Luke, 13/12): sin `-l`, `msks ssh`, `msks exec` y `msks cp` entran como el usuario del workspace (`msks create --user` / `"user"` en `POST /workspaces`; la fila lo devuelve como `login_user`, la lista como `user`) y solo si no tiene ninguno como `msks` (`session::login_user`). Antes entraban siempre como `msks` aunque la semilla crea el usuario nombrado (uid 1001, con las claves y el home) y los shares virtiofs se aplastan a su uid (`fsproc::guest_uid`), así que el shell no era el dueño de lo compartido. `-l` / `user@` siguen mandando; `msks agent`/`run` no cambian (root, `MSKSC_AGENT_USER`). Probado: test unitario; en KVM en nixos-mf (demonio 17c176f, imagen `nixos-base`) un workspace creado con `user: luke` da `luke` y `/home/luke` en ssh, exec y cp, uno sin usuario sigue dando `msks`, `-l msks` sigue funcionando. Los e2e `shell_runs_commands_through_the_guest_agent` y `parity_host_tool_call_over_the_workspace_socket` fallan igual en `main` en nixos-main (título OSC del shell del host, PATH de host-tool): no son de este cambio.

## Pendiente

**Logs:** `.cache/` (incluido `.cache/real-vm/<script>-<hash>.log`) se borró a petición del usuario. Las cifras de las pruebas reales están copiadas arriba; los logs ya no están en el repo.

**Falta por programar** (diferido, sin fecha):
- GUI: `screenshot` (necesita pantalla), dictado (audio) y atajos globales: no se pueden probar sin pantalla/audio; fuera hasta que alguien con escritorio los pruebe.
- `kernel-16k` (Asahi).
- `bridge`: falta a propósito (el puente -L ya lo da `msks proxy`/`forward`).
- Snapshot/restore: diseño en `docs/snapshot-design.md`, código en `chapi` y `scripts/snapshot-spike.sh` (sin ejecutar; necesita KVM).
- Consola de consentimiento: **hecha en la TUI** (pestaña Egress: a/o/f/d sobre solicitudes pendientes; 21c6fbd, probada con teclas, no en un terminal real). Web: no existe interfaz web.
- `VIRTIOFSD_SHA256` ya fijado por defecto (477d185c…, virtiofsd 1.13.2 de trixie, impreso por real-vm-test.sh sobre b6107fc), en el envoltorio docker y en el cuerpo del script.

**Falta por probar:**
- Virtiofs: probado en KVM (dfc0cee, ver decisión 1); falta repetirlo en otros hosts sin AppArmor/seccomp sueltos.
- Banco: «ssh listo» se mide con el reintento del cliente nuevo activo (`msks ssh`, espera 3 s tras un fallo de autenticación), lo que cuantiza a 3 s; para comparar usar `MSKSC_SSH_RETRIES=0`.
- Imagen Debian del original sin `virtio_balloon`: decidido documentar, no tocar (no se puede probar el build de Nix aquí; el aviso del daemon y `docs/usage.md` ya dicen cómo arreglarla). Las imágenes Alpine propias sí lo traen.
- `virtiofsd-as` en un host real con cloud-hypervisor (solo probado como root en contenedor con un virtiofsd falso).
- Fedora y NixOS en máquinas reales (en contenedor: Fedora PASS, Nix evalúa y construye; nada arrancó).
- La suite de Python del original contra el demonio Rust (no ejecutada; `docs/parity.md` va por nombre de fichero).
- `msks image check` con arranque en archivos de otros proveedores (solo `alpine-base:3.22`).
- Coste de CPU del balloon con cargas largas; por qué el RSS tras `dockerd` apenas baja a 256 MiB.
- Espera del socket tras un restart (226137c): 3 s, y hasta 15 s si `systemctl is-active msksd` dice activating/deactivating/reloading. Solo probado sin daemon (falla a los 3 s con el mensaje); el caso «unidad arrancando» no se ha ejercitado (aquí no hay systemd).
- Resultados de coordinación sobre b6107fc: arranque 0,68 s, ssh 1,13 s, resume 0,60 s (PASS). e457baf sin relanzar (solo cambia la búsqueda del helper).
- `USE_BUILTIN_RIPGREP=0` con `msks ssh` y un comando suelto.
- TUI y GUI en terminal/ventana real; TLS contra proveedores LLM reales.

**Decisiones resueltas del usuario (implementadas; probadas en KVM sobre dfc0cee, ver cada punto):**
1. virtiofs en `real-vm-test.sh` (9d049bf; **sustituido** después por `MSKSD_VIRTIOFSD_SANDBOX=chroot` sin `CAP_SYS_ADMIN`, ver arriba): opt-in `REAL_VM_VIRTIOFS=1` da `CAP_SYS_ADMIN` al contenedor; `REAL_VM_VIRTIOFS_APPARMOR=1` y `REAL_VM_VIRTIOFS_SECCOMP=1` solo si el sondeo `unshare` falla. Sin `--privileged`; repo `:ro`. **Probado en KVM (dfc0cee): PASA** con sandbox `namespace`, pero exige `CAP_SYS_ADMIN` + `apparmor=unconfined` + `seccomp=unconfined` (`pivot_root`); es decir, las tres variables.
2. Arranque silencioso (dfd7dc1): **retirado por decisión del usuario** tras medirlo en KVM sin mejora en «ssh listo» (Alpine 1,43/1,43 s; Debian 8,24/8,09 s; la ganancia de ≈0,4 s era hasta la consola). Se revirtió el default, la inyección en el cmdline del manifiesto y `MSKSD_KERNEL_QUIET`; el cmdline vuelve a ser el del original.
3. `drop_caches` en reposo (3031c46): `/etc/msks/idle-reclaim` en las imágenes Alpine; off con `msks.dropcaches=0` o `/etc/msks/no-idle-reclaim`. Probado contra un `/proc` falso (`scripts/idle-reclaim-test.sh`); **Probado en KVM (dfc0cee):** en Alpine funciona (caché 61912→6460 kB, RSS de cloud-hypervisor 162→114 MiB). En la Debian del original (script copiado a mano) la caché baja 691→30 MiB pero el RSS **no** baja (1006 MiB): esa imagen no trae el módulo `virtio_balloon` (`CONFIG_VIRTIO_BALLOON=m`, pero «Module virtio_balloon not found» en `/lib/modules/6.12.107+deb13-amd64`), así que con ella el balloon no devuelve memoria en ningún caso.
5. Balloon (decisión posterior, dea8b32, ed95ec0): sigue como opción. El demonio avisa si el guest no usa el balloon: tras el arranque consulta `GET vm.balloon-stats` de cloud-hypervisor (500 «feature was not negotiated» mientras ningún driver del guest se ha enlazado) cada ≤5 s y, pasado `MSKSD_BALLOON_GRACE_S` (60 s) sin driver, avisa en el log y pone `warnings` en la fila del workspace (`msks ls`/`info`/…: línea `warning:` en stderr; `--json` conserva el campo). Se borra al parar o si el driver se enlaza tarde; no se arregla la imagen desde msksd. Probado con fake-ch (e2e: sin driver, driver tardío dentro del margen, driver enlazado, balloon apagado). **No probado con cloud-hypervisor real**: que v54 responda 500 con ese texto es lectura de su código (`balloon.rs`, `Error::StatsNotNegotiated`), no una ejecución; un cloud-hypervisor sin la ruta da 404 y no avisa. Tras reiniciar msksd con un workspace en marcha no se vuelve a comprobar hasta reiniciar ese workspace. Variante de prueba: `VARIANT=balloon scripts/build-python-image.sh` (copia parcheada de `nix/` en un temporal; añade `virtio_balloon` a `runtimeModules` y `modules-load.d/msks-balloon.conf`; nombre `debian-balloon:13.6`); el parche se aplicó a una copia y la salida se revisó, pero el build de Nix no se ha ejecutado.
4. Tablas (19122e4): el cliente imprime tablas; `--json` global da JSON. Tests y scripts usan `--json`.

## Comparación con Python

Banco medido por el usuario/coordinación con Docker + KVM, mismo host, mismas imágenes de 51 MiB (la nuestra) y la de Python. Memoria = PSS del demonio y sus hijos, sin el hipervisor. **Datos pasados por el usuario; no medidos por esta mesa.** Los scripts del banco (`/tmp/msksbench/bench.sh`, `run.sh`) no están en el entorno de esta mesa, así que **no están copiados a `scripts/`**: pendiente de que el usuario los deje en una carpeta visible (o los pegue) para limpiarlos y guardarlos.

**Memoria**

| | Rust | Python |
|---|---|---|
| demonio en reposo | 12 MiB | 150 MiB |
| demonio con una VM | 14 MiB | 177 MiB |
| CPU en reposo | 0 ms/s | 4 ms/s |
| CPU por sesión (ssh) | 0,3 s | 2,4 s |
| hipervisor (cloud-hypervisor) | 106–110 MiB | 112 MiB |

**Tiempos (Rust → Python)**

| operación | Rust | Python |
|---|---|---|
| demonio listo | 0,11 s | 1,0–1,2 s |
| importar imagen de 51 MiB | 0,28–0,35 s | 1,0–1,1 s |
| `start` | 0,19–0,25 s | 0,84 s |
| ssh listo | 1,4–1,5 s | 2,4 s (el cliente Python tarda 0,4 s solo en arrancar) |
| parar | 0,16 s | 0,83 s |

**Suite Python sobre Python** (`python:3.14-slim`, `pytest src/msks/tests -n 8 -m "not real_guest" --no-cov`): 4483 pasan, 55 fallan, 359 errores, 81 saltados (GUI, macOS, `virtiofsd-as`; sin analizar la causa). La suite **no se ha ejecutado contra el demonio Rust**; el mapa de ficheros y la ejecución de los tests Rust equivalentes están en `docs/test-parity.md` y `scripts/parity-run.sh`.

**Diferencias de interfaz del cliente** (los dos clientes no son intercambiables hoy):
- La clave pública: Rust lee un fichero (`--ssh-key`/`MSKSC_PUBKEY_FILE`; también acepta el texto con `-` por stdin), Python pasa el texto.
- `msks ssh`: el `--` antes del comando.
- `create`: Python imprime texto; Rust, tabla (JSON con `--json`).
- `msks.yaml` no se comparte tal cual entre ambos.
- Socket: `MSKSC_SOCKET` (Python) frente a `MSKSC_URL` (Rust, `unix://…`).
- La imagen propia declara `provisioner: script`, que el importador Python rechaza (solo `cloud-init`; `PROVISIONERS = ("cloud-init",)` en `imagestore/catalog.py`). Al revés, el importador Rust acepta `cloud-init` y `script`.

**Imágenes: mismo contrato, distinto contenido.** Las dos son un archivo contenedor (`manifest.json`, `layer.tar` con `boot/vmlinuz`, `boot/initrd.img`, `disk/rootfs.ext4`, `disk/image.json` schema 2). Comparado leyendo `reference/msks-python/nix/` y `docs/images.md`:

| | Python (Nix: Debian, Fedora, NixOS) | msks-rs (Docker + Alpine) |
|---|---|---|
| tamaño | Debian 381 MiB (zst) | `base` 51 MiB, `dev` 334 MiB |
| init | systemd (networkd en Debian, NetworkManager en Fedora) | busybox propio, sin systemd |
| semilla de primer arranque | cloud-init (user-data cloud-config o script) | `seed.sh`: solo user-data `#!` |
| herramientas del agente | `pi`, Claude Code y `herdr` por usuario en `/etc/skel` y `/root`, Node oficial | `base`: nada; `dev`: Claude Code, Node, Docker, gcc, git |
| sshd, sudo, cuenta `msks` | sí (sudoers del usuario, postura de sshd para el plano TCP) | sí (cuenta `msks` uid 1000, sudo) |
| módulos KVM anidado y pila de egress interna (msksd dentro del guest) | sí | no |
| consola serie con autologin | sí | login normal de busybox |
| `/home` por fstab con reintento de montaje | sí | lo monta `rc.sysinit` |
| arranque a ssh | ≈2,4 s | ≈1,4 s |

Qué le falta a la nuestra respecto a lo que usan los tests `real_guest` de Python (`tests/test_smoke/`, que no se pueden ejecutar aquí): `pi` y `herdr` (`test_toolchain`, `test_dev_workspace`), unidades systemd (`test_system_unit`, `test_daemon_e2e`, los tests `nixos_*`), cloud-init y el user-data en formato cloud-config (`test_user_data`), msksd corriendo dentro del guest, y el autologin de consola. No se ha comprobado cuáles pasarían con nuestra imagen; por lo anterior, es de esperar que fallen todos los que dependen de systemd, cloud-init o la toolchain.

**¿Aceptar o emitir `cloud-init`?** El importador Rust ya acepta `cloud-init` y el demonio Rust ya escribe la misma semilla (cidata con user-data multipart) que el original. Falta la mitad del guest: nuestra imagen no entiende cloud-config. Recomendación (decisión del usuario, sin implementar): (a) mantener `script` para nuestras imágenes y documentar que solo sirven al demonio Rust; (b) si se quiere que el demonio Python las importe, declarar `cloud-init` solo si `seed.sh` interpreta las partes cloud-config que genera la semilla (usuarios, claves ssh, `write_files`, `runcmd`), lo que es trabajo en `images/common/etc/msks/seed.sh`, o llevar cloud-init a la imagen (más peso y arranque más lento). No emitir `cloud-init` sin eso: Python la importaría y el guest no aplicaría la identidad.

### Misma imagen en los dos demonios (banco)

`scripts/build-python-image.sh` construye con Docker (`nixos/nix`, red necesaria, volumen `msks-nix-store` como caché) la imagen Debian del original: `nix-build nix/guest.nix -A guest-x86_64` con el nixpkgs de `devenv.lock`. Deja `workspace-debian-<v>.tar.zst`, `image-archive-name`, `guest-manifest.json` y `SHA256SUMS`. `scripts/run.sh` + `scripts/bench.sh` (del usuario) la importan en ambos demonios y miden. **Sin ejecutar por mí** (no tengo Docker ni KVM).

Qué le falta a msksd para arrancarla (leído, no probado): el contrato coincide — archivo schema 2 con `capabilities.provisioner: cloud-init` (el importador lo acepta), cmdline del manifiesto (`console=ttyS0 root=/dev/vda rootfstype=ext4 rw`), `kernel_format: bzImage`, initrd y rootfs, semilla iso9660 `cidata` con user-data multipart, DHCP/DNS del host. No he encontrado nada que falte en el demonio; los riesgos son de ejecución real: cloud-hypervisor cargando el bzImage, el kernel del original con `isofs` para la semilla, y el tamaño del rootfs (el import lo copia entero; el banco necesita ≈15 GiB libres). Si falla algo, mirar primero el arranque con la consola serie.

**Primer resultado del banco con la imagen Debian** (`ec73055`, sondeo antiguo; sustituido por la tabla final de más abajo):

| Medida | Rust | Python |
|---|---|---|
| socket listo | 0,11 s | 1,32 s |
| PSS en reposo | 12 MiB | 149 MiB |
| PSS con VM | 14 MiB | 178 MiB |
| import de la imagen | 4,89 s | 10,78 s |
| create | 0,05 s | 0,66 s |
| start | 0,21 s | 0,96 s |
| stop | 1,08 s | 1,92 s |
| CPU total del demonio | 4,2 s | 12,5 s |
| ssh listo (medido desde el host, con el sondeo viejo) | 25,97 s (artefacto, ver abajo) | 9,81 s |
| cloud-init terminado (desde el host, mismo artefacto) | 26,76 s | 12,98 s |

**Corrección: la frase «ssh listo es peor en Rust» era falsa; era un artefacto del banco.** El bucle reintentaba `ssh` cada 0,2 s antes de que la VM tuviera la clave. El cliente Rust (10 ms de arranque) sumaba 3 fallos de autenticación y sshd lo bloqueaba (`PerSourcePenalties`: «drop connection … penalty: failed authentication», 8 veces en el journal); el cliente Python (0,5 s de arranque) se quedaba en 2 y no se bloqueaba. El balloon no influye (`rust-nb` igual). Dentro del guest, cloud-init acabó a Up 9,92 s (Rust) / 8,52 s (Rust sin balloon) / 7,78 s (Python), una pasada. Con un `sleep 12` antes del primer intento: ssh listo 12,45 s (Rust) / 14,48 s (Python), cloud-init 13,25 / 17,58 s. Es decir, el guest arranca igual de rápido bajo los dos demonios.

**Efecto para un usuario:** quien reintente `msks ssh` a mucha velocidad (un bucle, un script, un editor remoto) justo tras `msks start` puede acabar bloqueado unos segundos por sshd; el cliente Rust, por arrancar más rápido, llega antes a ese límite. Propuesta, **sin implementar**: que `msks ssh` espere a que el guest tenga la clave (por ejemplo, tras un `start` reciente, comprobar el puerto 22 y espaciar los reintentos ≥3 s tras un fallo de autenticación), o que `msks start --wait` devuelva cuando la clave esté plantada; hoy el demonio no sabe cuándo ocurre eso (no hay canal del guest al host).

**Banco corregido** (`bench.sh`): el sondeo espera 3 s tras cada fallo de autenticación (igual para los dos clientes; ≤2 penalizaciones vivas a la vez; resolución de «ssh listo» ≈3 s, anotado en el script) y reintenta a 0,5 s si no hubo autenticación. Métrica principal: las medidas dentro del guest (`guest-key-planted-uptime-s`, `guest-cloud-init-finished-uptime-s`, `guest-systemd-total`), más `probe-auth-fails` y `sshd-penalty-lines` (debe ser 0).

Diferencias entre lo que cada demonio da a la VM (código leído; ningún guest observado):
- Igual: payload (kernel, initramfs, cmdline), cpus, memoria, discos y orden (overlay qcow2 con backing, volumen home raw con el mismo `mkfs.ext4 -i 8192 -L`, seed iso9660 `cidata` de solo lectura), consola serie por socket, `console` apagada, NIC tap+MAC, `qemu-img create` idéntico, DHCP (mismas opciones, lease 3600 s), DNS (timeout 3 s, silencio al expirar), espera del montaje de `/home` en el seed. No hay vsock ni rng en ninguno.
- Distinto: **el balloon con `free_page_reporting`** (Rust, activado por defecto y por `bench.sh`; Python no lo envía): descartado como causa. Además el DNS de Python tiene caché de respuestas y el de Rust no.
- Sin diferencias de contenido observadas en el seed (no hay network-config en ninguno).

Diagnóstico opcional: `IMPLS="rust rust-nb python" DIAG=1 scripts/run.sh` guarda en `/cache/diag/<impl>/pass<N>/` la línea de cloud-hypervisor, `vm.info`, el seed, la consola serie y, por ssh, `systemd-analyze blame`/`critical-chain`, `cloud-init analyze blame` y `journalctl -b -o short-monotonic`.

**Tabla final** (`1fd9816`, imagen Debian del original, 3 pasadas por demonio, medianas Rust / Python; medido por el usuario; 0 líneas `penalty:` y 1 fallo de autenticación por pasada en ambos):

| Medida | Rust | Python |
|---|---|---|
| demonio listo | 0,11 s | 1,22 s |
| PSS en reposo | 12 MiB | 150 MiB |
| PSS con VM | 14 MiB | 178 MiB |
| CPU total del demonio | 4,1 s | 11,7 s |
| import de la imagen | 4,83 s | 9,97 s |
| create | 0,06 s | 0,66 s |
| start | 0,20 s | 0,91 s |
| stop | 1,17 s | 1,85 s |
| ssh listo desde el host (resolución ≈3 s; incluye el cliente) | 7,63 s | 10,76 s |
| dentro del guest: clave instalada (uptime) | 7,2 s | 6,8 s |
| dentro del guest: cloud-init terminado (uptime) | 7,50 s | 7,60 s |
| RSS del hipervisor | 998 MiB | 996 MiB |

El guest arranca igual bajo los dos demonios (empate dentro del ruido). La cifra de Python dentro del guest está recalculada a mano con las 3 muestras válidas: la salida llevaba una línea basura por el aviso «Permanently added…» del cliente (corregido en `bench.sh` con `2>/dev/null`).

### `msks ssh` espaciado tras un fallo de autenticación (divergencia respecto al original)

Hecho (`crates/msks/src/sshpace.rs`, documentado en `docs/usage.md`): tras un fallo de autenticación, el siguiente intento espera hasta que pasen 3 s (también entre ejecuciones distintas, con una marca por workspace en la caché del cliente), y dentro de una ejecución se reintenta una clave rechazada hasta 3 veces con 3 s de separación (`MSKSC_SSH_RETRIES`, 0 lo desactiva). Una clave realmente mala acaba a los ≈9 s con el error de ssh y un mensaje claro; no se cuelga. Solo cuenta «Permission denied» con salida 255; `rsync` no se espacia. El original no hace nada de esto. Probado: 8 tests unitarios (reintento que acaba entrando, clave mala acotada, 0 reintentos, espera entre ejecuciones, otros fallos sin reintento, captura del stderr de un hijo real). Sin comprobar en una VM real (ver la orden en el aviso).

- Identidad por workspace: `msks ssh/exec/cp/run` eligen la clave cuya pública coincide con la guardada en el workspace (`MSKSC_IDENTITY_FILE`, luego `~/.ssh/*` y `~/.config/msks/*`); sin coincidencia, error con la huella esperada.
- **Diferido: VMs que sobreviven al reinicio del daemon** (`KillMode=process`). `KillMode=mixed` se queda por defecto. El driver ya reencuentra el VMM por el pid file, pero faltaría, y no lo puedo probar sin KVM: que `msks-net` reconstruya el estado por VM (tap, nft, DHCP/DNS, endpoints del interceptor) de las VMs vivas al arrancar, reenganchar virtiofsd y la consola serie, y un test real de restart con una VM en marcha. Hasta entonces un restart mata las VMs (y `setup` solo reinicia si no hay ninguna).

- **Imágenes `base` y `dev` (decisión del usuario):** `base` es lo ligero (Alpine, init busybox, sshd, rsync, sudo; sin build-base, Docker ni agente: 51 MiB `.tar.zst`, rootfs 118 MiB con 50 usados, medido). `dev` es la completa, como sbx con Docker dentro: git, gh, ripgrep, curl, jq, tmux, build-base, Docker y Claude Code nativo; sin Node ni Python (Node solo se instala en el build para bajar Claude Code y se borra antes de comprobarlo). Tamaño de `dev` nuevo: **sin medir** (antes de quitar Node y Python: 358 MiB / 1445 MiB; eb2cb36). Sin construir aquí (`deb.debian.org` 403): lo debe probar quien pueda con `scripts/publish-images.sh dev`.
- **Intercambio de secretos en el cuerpo** (`interceptor.rs`, `swap_body`): además de cabeceras y query, el interceptor cambia el placeholder en el cuerpo de la petición si es texto (`application/json`, `+json`, `x-www-form-urlencoded`, `text/*`), sin `Content-Encoding`, con `Content-Length` ≤ 1 MiB, y solo si un secret cubre el host de destino (misma regla que en cabeceras). El secret se escapa según el tipo (JSON o percent-encoding) y se recalcula `Content-Length`. Binarios, comprimidos, multipart y cuerpos sin longitud (chunked) pasan sin tocar. Probado: tests unitarios y un e2e con upstream falso (72 ok en `msksd`). No probado: contra la API real. Cambio inverso: si hubo intercambio, la petición pierde `Accept-Encoding` y una respuesta de texto pequeña (misma regla) recupera el placeholder donde el API devuelva el secret (`scrub_response`; 73 ok). Diferido: bufferizar chunked, y la rotación de tokens OAuth (el refresh devuelve tokens nuevos que el demonio no puede guardar sin sesión de operador: decisión de seguridad pendiente).
- **`msks agent <ws>`** (antes `msks claude`; sin `-a` ni argumentos; el agente sale de `/etc/msks/agent` de la imagen, `dev` escribe `claude`; usa los mismos placeholders de claves que `run`) (sin KVM, solo test unitario de la línea remota): abre Claude Code por ssh con tty en el home del workspace; `msks ssh` sigue dando el shell. Decisión del usuario: `dev` no lleva Node; `msks run <agente>` instala Node y npm en el guest solo si faltan (`apk`, `apt-get` o `dnf` con sudo) y luego el npm del agente (codex, gemini, opencode, copilot). Claude y shell no lo necesitan. Probado: test unitario de la secuencia y de que es shell válido (`sh -n`); sin ejecutar en un guest.

## Encargo del coordinador (13/12): msks como reemplazo de Docker Sandboxes (`sbx` 0.55)

Objetivo: reemplazo abierto de sbx para ejecutar agentes (claude, codex, gemini, copilot) en microVMs rápidas y baratas, con herramientas por defecto y acceso controlado (sobre todo a LLMs), sin configuración previa. Fases (una tras otra; push y hash al cerrar cada una):

- **F1 Paridad con sbx**: matriz `docs/sbx-parity.md` (fuente: `docs.docker.com/reference/cli/sbx/`; no hay `sbx` en mi entorno) y lo que falte con la misma UX: `port publish/unpublish/ls`, `template save/load/ls/rm/inspect/prune`, `settings get/ls/set/unset`, `daemon status/start/stop/restart/logs`, `diagnose`, `reset` global, `create <agente>`, `attach`, `env` (`msks.yaml`), `mcp`, `volume`; `tui` ya existe.
- **F2 Secrets**: placeholders en la VM, sustitución en cabeceras y cuerpos (chunked/streaming incluidos), y en la vuelta tokens reales → placeholders nuevos guardados por el demonio; `secret set` con proveedores y hosts preconfigurados; e2e en ambos sentidos.
- **F3 Herramientas del host bajo demanda** (`msks host-tool ls/allow/deny`): diseño, política, auditoría y modelo de amenazas.
- **F4 Sesiones de agente**: `--continue/--resume`, persistencia (tmux), `agent ls`, suspend/resume con el agente dentro, `~/.claude` persistente.
- **F5 Red y LLMs**: allow-list por defecto, modos static/interactive, acceso a LLMs locales del host (`host.msks`).
- **F6 Rendimiento**: objetivos arranque ≤0,75 s, agente ≤1,3 s, resume ≤0,2 s, demonio ~30 MiB, CH 80-120 MiB; clones COW desde plantilla/snapshot; medir antes y después.
- **F7 Limpieza** y README de un paso.

Estado por fase: ver más abajo (se actualiza al cerrar cada una). Pruebas KVM nuevas van a `scripts/` (port, template, host-tool, resume de agente, secrets en respuesta); las lanza el coordinador.

### F1 (paridad con sbx): hecha el 13/12

Matriz en `docs/sbx-parity.md` («Matriz sbx 0.55»). Añadido: `msks port publish/unpublish` (sintaxis sbx), `msks template save` (ruta `POST /api/v1/images/save`; el disco raíz se aplana con `qemu-img convert`; el id de la imagen no es el hash del contenido para no leer un disco disperso entero), `msks settings`, `msks daemon`, `msks diagnose` (alias de `doctor`), `msks prune --all` (= `sbx reset`), `msks env` + `msksenv.yaml` (cada paso es otro verbo de `msks`), `msks mcp` (se registra con el CLI de cada agente al abrirlo). Diferido: `template prune`, `volume`, `kit`, `skills`, `daemon log-level`, `mcp auth`; fuera: nube de Docker. Comprobado: tests unitarios (msks 59, msks-images 10) y e2e `template_save…`, `port_publish…`, `prune_all…` con fake-ch. NO comprobado: nada de esto en KVM; `mcp` contra los CLI reales de claude/codex/gemini; `env` con un guest. Scripts: `real-vm-test.sh` (port publish contra el eco de real5) y `real-image-test.sh` (template save + arranque de la copia con el marcador).

## F2 — Secrets (en curso)
Comprobado (tests unitarios de `msksd`, 81 ok): swap de cuerpos chunked/grandes por streaming (`swapstream.rs`), scrub real→sentinel en SSE/texto, rotación de tokens (`rotate.rs`, tests de `walk`/`upsert`), más proveedores en `msks secret set` (openrouter, mistral, groq, xai, deepseek, cohere, together, npm, gemini).
No comprobado: rotación de punta a punta con un OAuth real o por KVM; carrera entre rotación y el siguiente request (el sentinel nuevo llega tras `kick`/reconcile). Las respuestas de texto salen ahora chunked (sin Content-Length).

### F2: cierre (13/12)
Documentados los proveedores y el scrub de respuestas en `docs/networking-and-secrets.md`; `real-vm-test.sh` tiene el paso «body swap» (sin ejecutar en KVM). Diferido: insertar la `Entry` rotada directamente en `ic.entries[ws]` (la carrera con el reconcile sigue sin medirse) y un test unitario de rotación por el interceptor (necesita una fila de workspace con `ssh_pubkey` ed25519 en el store del test).

### F1b: huecos contra `sbx 0.55` (13/12)
Hecho: `policy approval ls/respond/watch`, `secret import` y `-s/--sandbox`, `template prune/load/inspect`, `ls -q`, `--format table|json|yaml`, `diagnose --format github-issue`, `mcp inspect/load/unload`, agentes `cursor`/`kiro`/`droid`/`devin` con instalador bajo demanda (también en `msks agent`, solo si la imagen los nombra). `port ls` y `exec -e` ya existían. Matriz actualizada en `docs/sbx-parity.md`.
Comprobado: tests unitarios de `msks` (60 ok) y el e2e `parity_template_prune_ls_quiet_and_format_yaml`. NO comprobado: los instaladores de cursor/kiro/droid/devin (URLs sin verificar), `mcp load/unload` contra los CLI reales, `diagnose --format github-issue` en un host real.
Diferido: `attach --detach-keys` (a F4, con la sesión persistente), `mcp auth`, agente `docker-agent`. No aplica: ttl, move, schedule, volume, login, setup ssh.

### F3: herramientas del host bajo demanda (13/12)
Diseño: shims por vsock con lista de reglas (no dirs por virtiofs: un directorio del host de solo lectura no restringe argumentos ni deja auditar). En el guest, `/usr/local/bin/<tool>` es un enlace a `msks-guestd` (multicall por `argv[0]`; también `msks-guestd --host-tool NAME args`). Conecta por vsock al puerto 1025 (guest→host: CH entrega a `<vm>/vsock.sock_1025`, que `msksd` abre al arrancar el workspace). El demonio aplica reglas (`host-tools.json`: herramienta, patrones de argumentos, cwd, workspace; deny gana; sin regla = deny), exige que el cwd esté dentro de un directorio compartido (se traduce a la ruta del host), ejecuta la herramienta real como el dueño del workspace con entorno limpio (`PATH` fijo), con límite de 10 min, y escribe una línea de auditoría en `host-tools.log`. CLI: `msks host-tool allow/deny/ls/rm/log/shim/unshim`. API: `/api/v1/host-tools` (reglas solo para el operador). Modelo de amenazas en `docs/host-tools.md`.
Comprobado: tests unitarios de `msksd` (patrones, mapeo de cwd, reglas, llamada real con `echo`/`pwd` y auditoría), `msks-guestd` (el shim contra un host falso: stdin, stdout, stderr, código de salida, cwd), e2e `parity_host_tool_call_over_the_workspace_socket` (daemon con fake-ch y share: deny por defecto, allow, cwd fuera del share, log, rm).
NO comprobado: vsock real guest→host (paso nuevo en `real-vm-test.sh`, sin ejecutar), ejecución con cambio de usuario (el daemon como root; aquí solo se probó sin root), `shim` en una imagen real.
Diferido: confirmación interactiva por llamada (hoy la regla es el consentimiento), creación automática de shims al hacer `msks run`, soporte de tty (los tools del host van sin pty), límite de llamadas simultáneas.

### F4: sesiones de agente (13/12)
Hecho: `msks agent` corre dentro de una sesión tmux `msks-agent` del guest (`new-session -A`: crea o reengancha; sin tmux ejecuta directo). `-c/--continue` añade el flag de retomar de cada agente (claude/opencode/copilot `--continue`, codex `resume --last`, gemini `--resume`). `msks agent ls [ws]` lista las sesiones de los workspaces en marcha. `msks attach <ws> [--detach-keys C-\]` reengancha solo. Arreglo previo: el paso «body swap» de `real-vm-test.sh` ahora usa `POST /body` del probe y falla con 401 o rc≠0 (`50d7a69`).
Comprobado: tests unitarios (`msks` 64 ok, `msksd` 85 ok; las líneas de shell pasan `sh -n`). NO comprobado: tmux real (`status off`, `bind-key`, `list-sessions -F`), flags de resume salvo claude, `~/.claude` persistente entre reinicios. Paso nuevo en `real-vm-test.sh` (sin ejecutar): sesión tmux listada por `agent ls`.
Diferido: suspend/resume con el agente dentro (con mounts no se suspende; sin mounts el snapshot guarda la sesión tmux, sin medir).

### F5: red y LLMs (13/12) — parcial
Hecho: `msks policy preset [llm|packages|github|balanced] [-w ws]` (opt-in: añade reglas allow por host; no cambia ningún valor por defecto) y proveedores `ollama`, `llamacpp`, `lm_studio`, `vllm` en el proxy LLM (loopback del host, sin clave, HTTP). Comprobado: tests unitarios. NO comprobado: contra un ollama/llama.cpp real, ni el efecto de los presets en una VM.
Pendiente / necesita OK del usuario: una allow-list activa POR DEFECTO (cambia el modelo de seguridad: hoy sin reglas = todo permitido salvo consentimiento), y el modo static/interactive como valor por defecto.

### F6 y F7 (13/12)
F6: preparado, no medido. `scripts/perf-targets.sh` (lanza `real-image-test.sh` y `real-vm-test.sh`, compara con los objetivos, `MISSING` si falta la medida) y `docs/performance.md` (objetivos, lo que ya existe, diseño de clones instantáneos NO implementado). `real-vm-test.sh` instala `tmux` en el rootfs de real5, así que el paso de sesión de agente ya no se salta.
F7: clippy de `msks`/`msksd` sin avisos propios (quedan 2 de `msks-vmm`: demasiados argumentos); no había código muerto. README: sesiones de agente, host-tool, presets; enlaces a host-tools y performance. NO hecho: revisión línea a línea de `docs/` y `parity.md`.

## TUI propia y fin de la GUI (13/12)
- `msks` sin argumentos abre la TUI en un terminal (sin tty, la ayuda); `msks tui` sigue. Código en `crates/msks/src/tui/` (`screen` buffer con diff, `input` teclas y ratón SGR, `app` estado y teclas, `view` dibujo, `mod` bucle y API). Sin `ratatui` ni `crossterm`; usa `forward::RawTty`.
- Pantalla: tarjetas (estado, agente, ruta, CPU·RAM·disco·uptime, botones start/stop, exec, remove, info), a la derecha pestañas Network Log / Network Rules / Filesystem Rules, `c` asistente de creación (lanza `msks run`), `n` reglas globales, `Ctrl+s` = `msks diagnose`. En el log: `a` permite (resuelve el pendiente o añade a la lista), `b` bloquea (regla `deny` del workspace).
- Nuevo `GET /api/v1/stats` en `msksd` (RSS, CPU, uptime, disco asignado por VM en marcha; el cliente calcula el %).
- Comprobado: 15 tests de render, teclas y ratón sin terminal; una prueba con pty real (dibuja, abre el asistente, Esc, `^c`, restaura el terminal) sin demonio.
- No comprobado: contra un demonio vivo con VMs, `Enter` → agente y vuelta, allow/block reales, redimensionar, terminales distintos. El diseño sale de la descripción del usuario (la captura no llegó).
- Eliminados: `gui.rs`, `guiterm.rs`, `term.rs`, feature `gui`, `iced`, `alacritty_terminal`, `ratatui`, `crossterm`, `gui-shortcut`.

### Tanda de shares sin systemd y login de agentes (12/2026; 43951cf, 9b00ff5)
- Hecho: shares de virtiofs en las imágenes Alpine sin systemd (`/etc/msks/mounts.list` + mounter por arranque `50-msks-mounts`; con systemd siguen las unidades `.mount`). `msks run`/`--clone` esperan el montaje (`wait_mounted`, 30 s) y dicen claro si falta. Preset `agents` dentro de `balanced`. `refuse` de host-tools cierra drenando la entrada. `real-image-test.sh` prueba share montado/escribible y resolución de hosts de login; instala virtiofsd de trixie.
- Comprobado: tests de `msks-core`, `msks` (sbx, policy) y `msksd` (host_tools); bloque del seed ejecutado en Alpine (Docker) hasta `mount -t virtiofs`.
- NO comprobado: el montaje real en una VM Alpine, el dueño de los ficheros en el host, que la lista `agents` sea completa (solo Claude confirmado), que la carrera de `refuse` fuera la causa del fallo intermitente.
- Nota: en F4, «tmux» está obsoleto; las sesiones van por `msks-guestd` (`sessions.rs`), sin tmux.

### Shares bajo /home con la misma ruta que el host (OK del usuario; medido en sbx real por coordinación)
- sbx monta el workspace por virtiofs en la misma ruta, también bajo `/home`; su `/home` es parte del overlay de la raíz (sin volumen aparte).
- Hecho: se permite montar bajo `/home`; siguen prohibidos `/home` exacto y `/home/msks` (el `$HOME` del usuario del guest). `msks run` ya no desvía a `/workspace/<dir>` bajo `/home` (sí para `/proc`, `/sys`, `/dev`, `/run`, `/home` y `/home/msks`). Aviso de «whole home» se mantiene.
- Orden: Alpine monta `msks-home` en `rc.sysinit` antes del seed y de los per-boot (el mounter va después). Systemd: la unidad lleva `RequiresMountsFor=<padre>`, que arrastra `/home`.
- Comprobado: tests de `msks-core` (30), `msks` bin (75), `msksd` bin (89) y el e2e `host_mounts_lifecycle`. `real-image-test.sh` (paso del share): segundo share en `/home/work/share`, montado sobre el volumen, escribible, y ambos shares siguen tras parar/arrancar el workspace. `bash -n` OK.
- NO comprobado: nada de esto en VM real; ni la imagen NixOS (no hay script para ella; la unidad systemd solo se prueba como texto).

### `msks skills` (sintaxis de `sbx skills`)
- Hecho: store global en el host (`MSKSC_SKILLS_STORE` o `~/.local/state/msks/agent-skills`, con `skills-sources.json`); `add` (git `owner/repo`, URL https/ssh o directorio), `import`, `ls`, `rm`, `update`; `load`/`unload <ws>` copian por vsock (`cp::put`) al directorio de cada agente (claude `~/.claude/skills`, codex `~/.agents/skills`).
- Comprobado: tests unitarios de `msks` (81), e2e con el agente falso, y a mano `add` local, `add anthropics/skills` (clone real, 20 skills), `ls`, `rm`.
- Medido en sbx (15/12): opencode `~/.config/opencode/skills` y copilot `~/.copilot/skills` (coinciden con el código). sbx no tiene gemini; `~/.gemini/skills` queda sin verificar. NO comprobado: `load` en VM real; `update` contra un remoto.
- Diferido: entrega como sbx (share de solo lectura sobre el directorio del agente, `--skills` en `create`/`run`).

### `kit`, `volume`, `ttl`, `schedule` y skills por montaje (decisión del usuario, 15/12)
- Hecho: `create|run --skills off|readonly|readwrite` (share virtiofs del store sobre el directorio del agente; `create --agent` elige cuál, claude por defecto; ruta `/root/...` o `/home/<MSKSC_AGENT_USER>/...`). `msks volume create|ls|inspect|rm` + `--volume NAME:/guest[:ro|rw]`: directorio del host en `~/.local/state/msks/volumes/<n>` por virtiofs (sin cuota; decisión mía: sin tocar el demonio ni el esquema, y el dueño de los ficheros es el usuario). `msks ttl set|ls|rm` y `create|run --ttl`; `msks schedule add|ls|rm|run`: bucle del demonio (`msksd/src/lifecycle.rs`, cada 15 s, `MSKSD_LIFECYCLE_TICK_MS`) con dos tablas propias en SQLite (`workspace_ttl`, `workspace_schedules`; el esquema original no se toca); ejecuta por el agente del guest. `msks kit add|ls|inspect|rm` + `create|run --kit` (YAML propio, ver `docs/usage.md`).
- Comprobado: tests unitarios (msks 91, msks-core, msks-store 18, msksd 89) y e2e con fake-ch (`ttl_and_schedule_run_in_the_daemon_loop`, `kit_applies_at_create`); `volume` a mano con el binario.
- NO comprobado: todo lo que pasa en el guest real (montajes de volume y skills, ro de verdad, TTL con VM real, `schedule` con el agente real, kit con paquetes). `scripts/real-image-test.sh` lleva los pasos nuevos (sin ejecutar en KVM).
- Decisiones de detalle: default `--skills off` (no cambia valores por defecto); TTL por defecto para (no borra), `--rm` borra; el reloj del TTL arranca al fijarlo; un schedule con el workspace parado se salta esa ejecución; `--at` es hora local del host; un kit se aplica al crear (no en cada arranque).

### TUI: gráficas, recursos y colores (encargo del usuario, 15/12)
- Hecho: demonio con historial en memoria (anillo de 720 muestras cada 5 s = 1 h; `MSKSD_STATS_TICK_MS`) de RAM, CPU y disco por workspace y del host (`GET /api/v1/stats/history[?id=]`, `msksd/src/stats.rs`); `GET /workspaces/{id}/usage/procs|disk` (`usage.rs`: procesos y directorios grandes por el agente del guest con scripts `sh`+`awk`+`du`, desglose del disco en el host). TUI: botones de color por acción con foco, estado con color, medidores con umbral verde/amarillo/rojo, panel con borde y título, pestañas Resources (gráficas de bloques con ventana 5/15/30/60 min), Processes, Disk, Net Log, Net Rules, Folders (`1`–`6`, clic), vista del host con ranking (`o`), pie con teclas resaltadas, `NO_COLOR` y 16/256 colores. Sin dependencias nuevas.
- Comprobado: tests de `msks` (render de cada pestaña, resample, teclas, clic, NO_COLOR), `msksd` (parsers, anillo), e2e con fake-ch (`history_and_usage_endpoints`), scripts de procesos y disco ejecutados con busybox real (Docker alpine) y mawk; salida de la TUI en un pty con y sin `NO_COLOR`.
- NO comprobado: la TUI contra un demonio con VM real (procesos y `du` en un guest Debian/Alpine reales), el aspecto en cada emulador de terminal, carpetas compartidas/volúmenes en el desglose de disco (solo root, home, imagen y snapshot).
- Cambio visible: la pestaña por defecto pasa a ser Resources y los nombres de las pestañas son más cortos (Net Log, Net Rules, Folders).

### Login único de Claude (encargo del usuario, 15/12)
- Hecho: `msks login [--status|--token T|-|--no-browser]` y `msks logout` (`crates/msks/src/login.rs`): `claude setup-token` en un workspace temporal con pty, el cliente lee la pantalla (`session::TAP`), abre la URL con `xdg-open`, guarda el token en `~/.config/msks/login/claude.json` (0600). `sentinel_exports` mintea el servicio `claude-oauth` (`CLAUDE_CODE_OAUTH_TOKEN`, destino `api.anthropic.com`) también desde ese almacén. Siembra en el guest antes de lanzar claude (`seed_line`, con `jq`): `hasCompletedOnboarding`, `bypassPermissionsModeAccepted`, `projects[dir].hasTrustDialogAccepted`, `skipDangerousModePermissionPrompt`, tema y ajustes cosméticos del host; `DISABLE_AUTOUPDATER=1`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`.
- Comprobado: tests de parser (ANSI, URL y token partidos por ancho), almacén 0600, lista blanca de ajustes, siembra ejecutada con `jq` real sobre un HOME temporal; los nombres de campo y variables existen en el binario de Claude Code 2.1.348 (`grep` en el binario).
- NO comprobado (sin Claude real ni KVM): que `setup-token` imprima el token y la URL como se supone, que el proxy cambie el marcador en `Authorization` hacia `api.anthropic.com` con Claude real, que se evite de verdad el trust dialog y el aviso de bypass, y que `CLAUDE_CODE_OAUTH_TOKEN` con marcador sea aceptado por el cliente. No hay reconstrucción de imágenes.

### Estado de los workspaces tras reiniciar msksd (encargo de Luke, 16/12)
- Hecho: vigilante de estado como el `server/watcher.py` del original (`crates/msksd/src/watcher.rs`): cada `MSKSD_EVENT_POLL_S` (1 s por defecto, como `event_poll_s`) compara la fila de cada workspace con `Driver::info` y, si difieren, escribe el estado del VMM y publica `workspace.status`. Una pasada corre al arrancar, antes de servir la API, así que tras reiniciar el demonio o el host ya no aparecen VMs muertas como `running`. Mismas excepciones que el original: una fila `created` con VMM ausente/parado no cambia, y un arranque o parada en curso en este proceso es dueño de su fila (conjunto `AppState::in_flight`, mantenido en `announce`); un demonio que murió a mitad deja la fila sin marca y la pasada la resuelve. Extra respecto al original: al pasar de `running` a `stopped`/`absent` se paran los proxies y las esperas de consentimiento del workspace, como en `stop_clean`. Las filas de otro host (`host`) no se tocan.
- Tests: `pkill -x fake-ch` al final de `suspend_and_resume_through_snapshot` y `shell_runs_commands_through_the_guest_agent` mataba los fake-ch de todos los tests en paralelo; con el vigilante eso rompía `ttl_and_schedule_run_in_the_daemon_loop` (la fila pasaba a `stopped` y el schedule se saltaba). Ahora cada test mata solo sus VMMs (`kill_vmms_of`, por la ruta de su directorio). Probablemente era también el fallo e2e intermitente que cambiaba de test en cada ejecución.
- Comprobado: unit tests de la decisión (`watcher::tests`), e2e con fake-ch `status_follows_a_vmm_that_died` (VMM matado con la fila `running` → `stopped`, y vuelve a arrancar) y `a_restarted_daemon_does_not_list_dead_vms_running` (demonio y VMM muertos, demonio nuevo con sondeo de 1 h: fila `stopped` al servir); ambos fallan sin el vigilante. Visto en KVM antes del arreglo (nixos-mf, n=3): tras reiniciar el host, `ls` daba `running` sin ningún cloud-hypervisor.
- NO comprobado: en KVM con cloud-hypervisor real tras el arreglo; coste de sondear cada segundo con muchos workspaces (lee el pid file y `/proc` por workspace, como el original).

### El agente espera al seed antes de ejecutar (encargo de Luke, 17/12; cierra #15)
- Problema: `msks-guestd` responde unos segundos antes de que `msks-seed` termine, así que el primer `msks exec`/`ssh` tras arrancar podía ver `/refs` y `/space` vacíos, sin claves o sin el usuario (#15 era eso: comprobado demasiado pronto, no un fallo del clon).
- Hecho: `seed.sh` escribe `/run/msks/seed-done` al salir por cualquier camino (`trap … EXIT`, también sin `cidata`). `msks-guestd --seed-gate MARCA` (unidad de NixOS y `rc.sysinit` de Alpine) retiene cada `Exec` (también sesiones) hasta que existe la marca; `List` y `SetTime` responden al momento. La espera tiene tope: 120 s desde que arranca el agente (`SEED_GATE_CAP`); pasado el tope, el comando corre con un aviso en stderr, así que un seed atascado no deja el workspace inaccesible ni hace esperar 120 s a cada comando. Sin la opción (tests, otras imágenes) no hay espera.
- Comprobado: unit tests de `msks-guestd` (espera hasta la marca, aviso pasado el tope, `List` no espera). En KVM (nixos-mf, imagen `nixos-base` de esta rama, n=2): el primer `exec` que responde ya ve los dos montajes virtiofs y la marca, en el workspace y en su clon; el agente arranca a 5,9 s y el seed acaba a 7,1 s.
- NO comprobado: imagen Alpine; el aviso del tope con un seed atascado de verdad.

### Pings en los websockets (encargo de Luke, 17/12; D1 de la comparación con msks 0.15.2)
- Problema: msksd no mandaba pings por websocket (el original: uvicorn, ping cada 20 s y cierre si no hay respuesta en 20 s). Un cliente que desaparecía sin FIN (portátil suspendido, cable fuera) dejaba su socket abierto y, en `/api/v1/events`, su registro de decider: las nuevas retenciones esperaban 120 s en vez de fallar al momento con `no_decider`.
- Hecho: `crates/msksd/src/keepalive.rs`, usado por los dos bucles de websocket (`events::serve` y `forward::pump`: consola, exec y forward): ping cada `MSKSD_WS_PING_INTERVAL_S` (20 s); si el cliente no manda nada (pong u otro frame) en `MSKSD_WS_PING_TIMEOUT_S` (20 s) tras el ping, se suelta el socket y, en events, se da de baja su decider como en un cierre normal.
- Tests: `test_pubkey()` del e2e reescribía el mismo fichero en cada llamada; con tests en paralelo uno lo leía vacío («the public key file must carry exactly one line (found 0)»), fallos que rotaban de test en test. Ahora se escribe una vez por proceso.
- Comprobado: unit tests (`keepalive::tests`, `forward::tests::a_silent_client_is_dropped` y `a_client_that_answers_pings_stays` con upgrade axum real), e2e `a_silent_events_client_is_dropped` (cliente que nunca contesta: recibe un ping y el demonio cuelga antes de 5 s; con intervalo de 3600 s falla, sigue abierto a los 10 s). `msks events` real contra un demonio con pings de 0,3 s sigue conectado a los 5 s. 5 ejecuciones completas de `cargo test --workspace`: solo los 3 fallos ya conocidos en nixos-main.
- NO comprobado: en KVM; `msks ssh`/`exec` largos y callados con pings (análisis de código: el cliente lee siempre, tungstenite contesta el pong al leer).
- Pendiente aparte: una retención ya abierta cuando cae su decider sigue esperando su plazo; solo las nuevas fallan rápido.
- D2 (mismo encargo): un decider que anuncia un nombre que tienen varios dueños recibe `egress.decider_rejected` con la ambigüedad (`StoreError::Ambiguous`, el mismo texto que el 409 de la API), como `resolve_decider_workspace` del original; antes decía `unknown workspace`. e2e en `egress_posture_surface` (la fila del segundo dueño se inserta con `msks-store`, nueva dev-dependency de `msks`); falla sin el arreglo.
- D3 (mismo encargo): `ConsentEngine::resolve` devuelve `Resolved { NotHeld, Gone, Decided }`. Una retención sacada sin decisión guardada (un timeout ganó la fila o falló la escritura) se deniega y responde 200 `{"decision": "deny", "reason": "gone", "duration": "once"}` como `built_verdict` del original (antes 404), y su fila pendiente se expira al momento (`consent_expire_pending`) para no bloquear el destino hasta el reaper de arranque. Unit test `a_hold_whose_row_was_lost_is_gone_and_denied`; la rama de escritura fallida no está probada.

### `msks egress watch` sigue leyendo mientras pregunta (17/12; regresión del keepalive, #17)
- Problema, visto en KVM (nixos-mf, msksd `9fe8381`, n=1 y control n=1): con los pings de #17, `msks egress watch` sin `--auto` dejaba de leer el websocket mientras esperaba la respuesta en stdin (`stdin.next_line().await`), no contestaba los pings y el demonio lo soltaba a los ~40 s: las retenciones nuevas de ese rato fallaban con `no_decider` y, tras responder, el cliente moría con «Broken pipe».
- Hecho: `next_line` espera la respuesta con `select!` sobre stdin y el socket; los frames que llegan mientras tanto se guardan en una cola y se procesan después.
- Comprobado: unit test `the_prompt_keeps_reading_the_socket`. En KVM: decider manual que contesta `y` a los 60 s → curl del guest sale (301) y el cliente sigue conectado (recibe `egress.resolved`); el cliente anterior, mismo guion, contesta pero muere con «Broken pipe».

### Tanda de pruebas a mano del usuario (17/12)
- Hecho: quitados `ssh` (alias), `port publish` y `port unpublish` (`port add`/`rm` hacen lo mismo; `envfile`, TUI, e2e y `scripts/real-*.sh` pasan a `shell`/`add`/`rm`); `console` oculto; TUI: `r` borra (también `d`); `msks agent` entra en la primera carpeta montada rw (antes `$HOME`) y siembra la confianza ahí; ajuste `volumes.dir` (`msks settings set volumes.dir /ruta`, sin mover los viejos); Tab para `run`/`login` (agentes), `kit inspect|rm`, `--image`, `--volume`, `--kit`; `daemon status` separa la memoria del demonio de la de su unidad (que cuenta VMs y caché); mensajes de `login` reordenados.
- Comprobado: tests unitarios de `msks` (113) y e2e `port_publish`, `agent`, `shell`, `completion`, `console`, `sbx_verbs`; completado bash simulado con `COMP_WORDS`.
- NO comprobado: `volumes.dir` con virtiofs en otra ruta; login real; TUI en terminal real; `agent` entrando en el directorio con Claude real.
- Scripts tocados: `scripts/real-vm-test.sh`, `real-image-test.sh` (solo nombres de verbos). No hay que reconstruir imágenes.
- (17/12, 2.ª tanda) `console` borrado (verbo y e2e; el websocket `/console` de la API sigue); TUI: `d` ya no borra, solo `r`; `n` solo para el operador (la TUI sondea `/api/v1/policy` al abrir; sin permiso no muestra la tecla y avisa); `daemon status` solo da la memoria del demonio (VmRSS); Tab de `settings get|set|unset`. Comprobado: unit (113) y e2e filtrados (19).
- (17/12, 3.ª tanda) `msks template build -t NAME[:VER] [-f Msksfile] [--open-network] [--verbose]` (`crates/msks/src/build.rs`): FROM/RUN/COPY/ENV/AGENT, sandbox temporal por el agente (root), guarda con `/api/v1/images/save`, sin caché. Comprobado: 4 tests unitarios (parser, script de RUN, COPY dentro de la carpeta) y errores de CLI sin demonio. NO comprobado: construcción real en KVM (RUN, COPY, ENV, AGENT, limpieza, guardado); e2e con `fake-ch` no hecho. Docs en `docs/images.md`.

### Un decider para varios workspaces (18/12; #13, paridad de uso diario)
- Comprobado en KVM (nixos-mf, msksd `4a2012a`; el código de consentimiento no cambia hasta `11ec3d4`), dos workspaces `nixos-base` en `interactive` y clientes websocket propios: (1) un socket que anuncia A y B retiene en los dos; allow/deny por REST llegan al guest (curl 200 / rechazado en 0,1 s); (2) al cerrar ese socket los dos se quedan sin decider y lo nuevo se deniega al momento; (3) dos sockets del mismo dueño, uno por workspace: cerrar el primero solo quita A, B sigue reteniendo; (4) `egress.request`, `egress.resolved` y `egress.rules` llegan a todos los sockets de events del dueño, sean decider o no. Igual que `DeciderRegistry` del original: registrarse solo añade, la única baja es cerrar el socket.
- Hecho: unit test `one_decider_for_many_workspaces` (`consent.rs`) con los dos patrones; las denegaciones sin decider deben llegar en menos de 1 s (si `deregister` no da de baja, el test falla en 1 s en vez de esperar el plazo). El e2e con `fake-ch` no puede abrir una retención (no hay red de guest), por eso es de unidad.
- A tener en cuenta (como el original): un decider que se registra recibe primero las retenciones pendientes del workspace; una segunda conexión a un destino ya retenido se deniega al momento.

## Tanda 18/12 (data dir, settings, build)
HECHO: `template build` (cada paso como una sola línea; el ejemplo copia a `/etc/profile.d`), `image rm` por prefijo, importar reemplaza `name:version` (salvo imágenes en uso), `settings` con `data.dir` (volúmenes, skills, sesiones; sustituye a `volumes.dir`; se quitó `ssh.retries`), `msksd setup --data-dir DIR` (`images/`, `vms/`, `volumes/` de `/var/lib/msksd` pasan a enlaces a DIR; la base de datos y las CA se quedan; ACL `u:msksd:x` en las carpetas padre; `DIR/users/<usuario>` para el cliente; `/etc/msks/data-dir`; `--uninstall` lo deshace). El aviso de espacio y `msks df` miden el disco de `vms/`.
COMPROBADO por el usuario en Fedora/KVM (18/12): create/start/shell con discos en `/mnt/1TB/.msks`, volumen en `users/<u>/volumes`, `template build` + alias, reinicio del sistema con el servicio activo. Tests unitarios: msksd 104, msks-images 14.
SIN COMPROBAR: `AGENT` y `--open-network` del build, login real de Claude, TUI en terminal real, `msks agent` con Claude, SELinux con otros destinos, el reemplazo al importar con workspaces en uso (sin test).
DECISIONES: se mantiene el reemplazo al importar (se aparta del original); las VM mueren al parar `msksd` (KillMode=mixed; mantenerlas vivas sería otro diseño).

## Tanda 19/12 (agentes libres)
HECHO: `create` avisa si la imagen no trae agente; `run`/`agent` entran como `msks`; logo y prompt en las imágenes Alpine. AGENTES LIBRES: se quitó la tabla fija (`sbx::AGENTS`, `skills::DIRS`, lista de la TUI). Cada imagen define sus agentes en `/etc/msks/agents.d/<nombre>` (`command`, `auto`, `install`, `resume`, `skills`, `mcp`, `seed`); `/etc/msks/agent` es el predeterminado. `msks agent`/`run` leen la definición dentro del guest. `Msksfile`: `AGENT nombre clave=valor …` (con comillas); `AGENT nombre` solo exige que la imagen base ya la tenga. `--skills` usa `--skills-dir` (por defecto `.claude/skills`) en vez de `--agent`. TUI: el agente se escribe. `alpine-dev` trae la definición de claude (`images/dev/post.sh`). Ejemplos: `examples/msksfile/agents.Msksfile`.
COMPROBADO: tests unitarios de `msks` (definiciones ejecutadas con `sh` contra una carpeta falsa, parser de `AGENT`, TUI) y e2e filtrados.
SIN COMPROBAR: todo en una VM real (hay que RECONSTRUIR `alpine-dev` y las imágenes por `agents.d` y `profile.d`); `AGENT` del build; instaladores de codex/gemini/etc. (de la documentación de cada CLI).

## Fase: sistema operativo elegible (PLAN, sin código)
DECIDIDO (19/12, usuario): se pide con `FROM` del `Msksfile` (`FROM debian:12`, `FROM ubuntu:24.04`); arranque con systemd + `msks-guestd` propio (sin cloud-init); instalación con la herramienta de la distro dentro de una VM constructora; primero Debian y Ubuntu, luego NixOS; Fedora después. No se publican imágenes por distro/versión: cada uno las genera.
DISEÑO:
1. `build.rs`: si `FROM` no es una imagen local (`name[:ver]`) y es `distro:versión` conocida, el build primero crea la imagen del sistema y luego sigue con los pasos. Prefijos reservados: `debian:`, `ubuntu:`. Sin caché propio, pero la imagen de sistema se guarda como `debian:12` y las siguientes builds la reutilizan (se borra con `msks image rm`).
2. VM constructora: `alpine-base` con un disco extra vacío (ext4 raw, tamaño por `--disk`, por defecto 4 GB; en tests MB), red abierta solo durante este paso. Dentro: `apk add debootstrap` (red aprobada por el usuario al lanzar el build; el aviso lo dice), `debootstrap --include=systemd,systemd-sysv,iproute2,sudo,… <suite> /mnt <mirror>`. Las firmas las verifica debootstrap con el llavero de la distro.
3. Dentro del chroot: kernel (`linux-image-cloud-amd64` / `linux-image-virtual`) e initramfs, usuario `msks` uid 1000 con sudo, unidades systemd: `msks-guestd` (vsock 1024), red por DHCP (`systemd-networkd`), montaje de `msks-home` en `/home`, hostname, `/etc/msks/agent(s.d)`. `msks-guestd` estático (musl) se copia desde la imagen constructora.
4. Resultado: disco raíz + kernel + initrd guardados como imagen (mismo formato que las Alpine, `POST /api/v1/images/save`). El demonio arranca con el kernel/initrd de la imagen (hoy ya admite ambos: Alpine los trae).
5. Camino NixOS: se mantiene `images/nixos/` (se construye con Nix en el host del usuario); no usa este mecanismo en esta fase.
PROBLEMAS ABIERTOS (hay que medirlos en KVM, los lanza coordinación): (a) que el kernel de Debian/Ubuntu arranque directo con cloud-hypervisor v54.0 (virtio-blk/vsock/fs como módulos: el initramfs debe cargarlos); (b) tamaño y tiempo del build (descarga de ~200–400 MB, minutos); (c) `--open-network` del build sigue sin probar y esta fase depende de él; (d) espacio del disco extra: se mide con `msks df`; (e) apagado limpio con systemd (el `stop` actual mata la VM).
FUERA DE ESTA FASE: Fedora (`dnf --installroot`, kernel a probar), Arch, macOS; imágenes publicadas por distro.
ORDEN: 1) VM constructora + disco extra y kernel desde dentro de la imagen (comprobar con `real-image-test.sh`); 2) `FROM debian:12`; 3) Ubuntu; 4) docs (`docs/images.md`); 5) NixOS aparte.

## Definición del agente en `nixos-dev` (22/12; #13, paridad de uso diario)
- Problema: desde los agentes libres (`8dcb763`) `msks agent` necesita `/etc/msks/agents.d/<nombre>`. `nixos-dev` solo traía `/etc/msks/agent` = `claude`, así que `msks agent` paraba con «this image has no definition for the agent claude».
- Hecho: `images/nixos/dev.nix` escribe `/etc/msks/agents.d/claude` con la misma definición que `images/dev/post.sh` (Alpine), sin `install` (Claude Code viene de nixpkgs). README de `images/nixos` al día.
- Comprobado en KVM (nixos-mf, msksd `4a2012a`, cliente `6575b64`, imagen `nixos-dev:26.11` de `9fe8381`, n=1): sin el fichero, el error de arriba; con el mismo fichero puesto a mano, `msks agent` arranca `claude --dangerously-skip-permissions` como `msks`, con `IS_SANDBOX=1`, `CLAUDE_CODE_OAUTH_TOKEN` = marcador y la bienvenida ya aceptada. El módulo evalúa exactamente a ese texto (`nix-instantiate --eval`).
- NO comprobado: la imagen reconstruida con este cambio (no se ha construido ni arrancado).

## `msks agent` comprueba el agente antes de crear marcadores (22/12; #13)
- Problema: `msks agent` creaba el marcador `claude_oauth` del workspace antes de que el guest comprobara `/etc/msks/agent` y `/etc/msks/agents.d/<nombre>`; un arranque fallido dejaba un marcador colgado (visto en KVM, n=2).
- Hecho: antes de `sentinel_exports`, `msks agent` ejecuta en el guest solo el cargador de la definición (`agent_check_line`); si falla, sale con su código y el aviso del guest, sin crear nada.
- Comprobado: unit test `agent_check_mints_nothing_without_a_definition` (sin agente, sin definición, con definición). En KVM (nixos-mf, msksd `4a2012a`, imagen `nixos-dev:26.11` sin `agents.d`, login falso): aviso de siempre, salida 1, ningún marcador ni caché.
- Tests: `cargo test -p msks --bin msks -- --test-threads=1` 120 bien. En paralelo `definitions_decide_how_each_agent_starts` y `a_missing_command_is_installed_with_the_definition` fallan a ratos también en `main` (12/15): `try_line` usa la misma carpeta para los dos (pid + `defs.len()`).
- NO cambiado: `msks run` (crea su propio workspace) sigue creando marcadores antes de comprobar la definición.

## `msks rm` y `prune` revocan los marcadores de `run`/`agent` (22/12; #13)
- Problema: el demonio guarda un marcador aunque su workspace se borre (`delete_workspace` no toca `secrets`), y después ya no se puede revocar por nombre. Los de `run`/`agent` (`claude_oauth`, `anthropic`, …) quedaban colgados, y también su entrada en `sentinels.json`.
- Hecho: antes del `DELETE`, `msks rm` y `msks prune` revocan por id los marcadores con nombre de servicio y limitados a ese workspace solo (`minted_for`), y quitan sus claves `<id>/…` de la caché. Los creados a mano (otro nombre, varios workspaces o de todo el dueño) no se tocan. Los fallos solo avisan: el borrado sigue.
- Comprobado: unit test `only_the_placeholders_run_minted_for_the_workspace_are_revoked`. En KVM (nixos-mf, msksd `4a2012a`): tras `msks rm`, `claude_oauth` del workspace revocado y caché vacía; un `cs_keep` hecho a mano para el mismo workspace se queda.
- Tests: `cargo test -p msks --bin msks -- --test-threads=1` 121 bien (los dos tests de `try_line` fallan a ratos en paralelo también en `main`).
