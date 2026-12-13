# Auditoría de dependencias

Qué necesita msks fuera de su propio código, para qué, si se puede sustituir y
qué recomiendo. Fecha: 2026-12-13, sobre el HEAD de la rama `main`.

Convención: «comprobado» = mirado en el código o medido aquí; «supuesto» = lo
sé de memoria o es una estimación. Nada de lo que recomiendo sustituir se ha
hecho salvo lo marcado «hecho».

## a) Binarios del host

Los usa `msksd` (o el cliente `msks`) invocándolos como procesos. `msks doctor`
los comprueba y dice el paquete que falta (`crates/msksd/src/host.rs`).

| Binario | Para qué | ¿Código propio? | Coste / riesgo | Recomendación |
|---|---|---|---|---|
| `cloud-hypervisor` (v54) | El VMM: arranca cada microVM | No: es el producto base | — | Mantener. Obligatorio. |
| `virtiofsd` ≥ 1.13 + `virtiofsd-as` (propio) | Carpetas del host montadas en el guest (`--mount`). `virtiofsd-as` es nuestro y lanza virtiofsd con el usuario del dueño | No: es un servidor FUSE/vhost-user entero | Reimplementarlo = meses y superficie de seguridad | Mantener. Ya es opcional (aviso, no error): sin él no hay montajes. |
| `qemu-img` | **Quitado (13/12, OK del usuario).** Antes: overlays qcow2 (`create -b`, `info`, `resize`, `rebase`, `convert`) | Hecho: `msks-images/src/qcow2.rs` (ver nota de diseño abajo) | Medio (metadatos de disco) | Comprobado contra `qemu-img check/info/convert` reales (imágenes de qemu, comprimidas deflate y zstd, cadenas, 3 TiB). **Sin probar que cloud-hypervisor abra nuestros overlays** (necesita KVM). Cambio de comportamiento: `rebase` seguro (fusionar diferencias) ya no existe; se rechaza si la base vieja sigue y difiere |
| `mkfs.ext4`, `resize2fs`, `e2fsck` (e2fsprogs) | Volumen `home` de cada workspace: crear, crecer, comprobar | `mkfs` se podría sustituir por una plantilla ext4 vacía comprimida y `truncate`; `resize2fs` y `e2fsck` no | Medio: la plantilla fija etiqueta e inodos | Mantener. e2fsprogs viene instalado en toda distro de escritorio. |
| `mkisofs` (genisoimage / cdrkit) | **Quitado (13/12, OK del usuario).** Antes: ISO `cidata` del cloud-init | Hecho: `msks-vmm/src/iso.rs` (ISO 9660 + Joliet + Rock Ridge, unos 300 renglones) | Bajo | Comprobado contra `isoinfo` de cdrkit (`scripts/iso-ref-test.sh`); sin probar en un guest cloud-init real |
| `nft` | Reglas de red y de egress por workspace (tablas `nftables`) | Posible con netlink (`nf_tables`) pero enorme | Alto | Mantener. |
| `ip` (iproute2) | Crear/borrar el tap, dirección, `link up`; y detectar la interfaz de salida (`ip route show default`) | Sí: ioctl `TUNSETIFF`/`TUNSETPERSIST`, `SIOCSIFADDR`, `SIOCSIFFLAGS`; la interfaz de salida está en `/proc/net/route` | Medio-bajo (unos 150 renglones con `libc`) | **Propuesta (pide tu OK).** Prioridad baja: iproute2 está en todas partes. |
| `conntrack` | Borrar entradas de seguimiento al cambiar el egress | Posible con netlink | Medio | Mantener; ya es solo aviso. |
| `zstd` | **Quitado (13/12, OK del usuario).** Antes: atajo opcional para descomprimir `.tar.zst` | Hecho: solo el decodificador `ruzstd` | Más lento | Medido en release: imagen `dev` (1,34 GB descomprimida, 337 MB comprimida) 5,5 s con `ruzstd` frente a 1,7 s con `zstd` (≈3,2× más lento); `base` (157 MB) 0,56 s. Import único, no afecta al arranque |
| `systemctl` | `msksd setup` instala y arranca el servicio; el cliente lo consulta en `doctor` | No (es el init del sistema) | — | Mantener; sin systemd, `setup` lo dice y se lanza `msksd serve` a mano. |
| `useradd`, `groupadd`, `usermod` | Solo `msksd setup`: cuenta de servicio y grupo de acceso | Ya vienen con el sistema (shadow-utils) | — | Mantener. Los usa solo `setup`. |
| `firewall-cmd` | Solo si está instalado: abre la zona para el tap en Fedora (`setup`, `--uninstall`) | No | — | Mantener, opcional. |
| `loginctl` | Solo `setup`: usuarios con sesión, para ponerlos en el grupo | Sí: leer `/run/systemd/sessions` | Bajo | Mantener (opcional, un uso). |
| `modprobe` | Solo `setup`: `tun`, `vhost_vsock`, etc. | No | — | Mantener. |
| `apt-get` / `dnf` / `nix` | Solo `setup`: instalar paquetes que falten (pide confirmación) | No | — | Mantener. |
| `sudo` | El cliente se re-lanza con sudo para `msks uninstall` | Se puede quitar pidiendo al usuario que lo ejecute | Bajo | Mantener, un uso. |
| `tar`, `ssh-keygen`, `curl`, `sha256sum`, `pkill` | **Solo tests** (e2e y unitarios), no el producto | — | — | Nada que hacer. |
| `stty`, `cp` | **Hecho (8141923):** `stty` → `termios`/`ioctl` en el cliente; `cp --reflink --sparse` → `FICLONE` y copia por extensiones `SEEK_DATA`/`SEEK_HOLE` en el demonio. Sin crates nuevos | — | Comprobado con tests y e2e de clonado; el modo raw del terminal **no se ha probado con un terminal real** | — |

Kernel del guest: no es del host. Va **dentro de cada imagen** (`linux-virt` de
Alpine en las imágenes propias) y cloud-hypervisor lo arranca directo. El host
necesita `/dev/kvm`, `/dev/net/tun` y el módulo `vhost_vsock`/`vsock` (los
comprueba `doctor`).

Sin tmux, ssh ni rsync en host ni en guest: las sesiones de agente las mantiene
`msks-guestd` (ver `docs/sbx-parity.md`).

## b) Paquetes dentro de las imágenes propias (Alpine)

Más `msks-guestd` (nuestro, estático) en `/usr/sbin`. Recetas en
`images/<receta>/packages`.

| Imagen | Paquetes | Para qué | Comentario |
|---|---|---|---|
| `base` | `alpine-baselayout busybox musl` | Sistema mínimo, init busybox propio | Imprescindibles. |
| `base` | `shadow` | `useradd` al construir la cuenta `msks` (uid 1000) | Solo hace falta al construir; quitarlo del rootfs final ahorra espacio (**supuesto**, sin probar que nada lo use luego). |
| `base` | `sudo` | El usuario `msks` puede escalar | El agente ya entra como root; se podría quitar (**cambia el comportamiento**: pide OK). |
| `base` | `e2fsprogs` | `resize2fs` dentro del guest para crecer el home | Necesario mientras el home se crezca desde dentro. |
| `base` | `ca-certificates` | Confianza TLS (incluida la CA del interceptor) | Imprescindible. |
| `base` | `linux-virt`, `mkinitfs` | Kernel e initramfs | `mkinitfs` solo se usa al construir. |
| `dev` | `bash git github-cli curl jq grep ripgrep less nano unzip file procps-ng strace` | Herramientas de desarrollo habituales | Comodidad; cada una se puede quitar sin romper msks. |
| `dev` | `build-base libgcc libstdc++` | Compilar; `libgcc/libstdc++` los necesita Claude Code | Pesado (compilador); es el precio de «dev». |
| `dev` | `docker docker-cli-compose iptables` | Docker dentro del guest (como sbx) | Pesado; `iptables` lo pide dockerd. |
| `dev` | `openssh-client` | `git` por SSH | **Resto de ssh:** msks ya no usa ssh para entrar; solo lo necesitan los remotos `git@…`. Propongo quitarlo (pide tu OK: los remotos SSH dejarían de funcionar dentro del guest). |
| `dev` | Claude Code (binario nativo, descargado al construir) | El agente por defecto | Descarga en el build; las URLs de otros agentes no están verificadas. |

`tmux` **ya no está** en ninguna imagen (58ac893).

Las imágenes del original (Debian + cloud-init) traen sus propios paquetes y
**no** llevan el agente: no son parte de esta auditoría.

## c) Crates de Rust

Método (comprobado): `cargo tree -e normal --no-dedupe` por binario, sin la
feature `gui`; cuenta paquetes únicos (excluye `[build-dependencies]` y
`[dev-dependencies]`, así que el número real al compilar es algo mayor).

- `Cargo.lock`: **635** paquetes (incluye la GUI `iced`, que es opcional).
- Sin `gui`: `msks` **237**, `msksd` **251**, `msks-guestd` **16**,
  `virtiofsd-as` **1**. La unión de lo que entra en alguno de los cuatro
  binarios es **287**.
- Tamaño de los binarios release de un build anterior (no del HEAD):
  `msks` 8,6 MiB, `msksd` 16,9 MiB (con `strip`, LTO fino).
- Con `--features gui` entran unos 350 paquetes más (`iced`, `tiny-skia`,
  `alacritty_terminal`…): 635 menos los 287 de arriba, aproximado.

Lo que más pesa (paquetes en el subárbol; «exclusivo» = solo llega por esa
dependencia):

| Dependencia | Subárbol (exclusivo) | Para qué | ¿Sustituible por código propio? | Recomendación |
|---|---|---|---|---|
| `age` (con `ssh`) vía `msks-age` | 132 (≈77) | Cifrado de secretos compatible con el original (`age` con claves ssh-ed25519/ssh-rsa) | No: es cripto y el formato es contrato | **Mantener.** Es la dependencia más pesada; arrastra `i18n-embed`, `rust-embed`, `rsa`, `scrypt`… sin opción para quitarlos (**comprobado** que no hay feature; **supuesto**: `rsa` tiene un aviso RUSTSEC conocido sin parche, no lo he pasado por `cargo audit` aquí). |
| `axum` + `axum-server` + `tower` | 89 / 60 / 37 | API REST del demonio (HTTP/1, WebSocket, TLS) | Posible sobre `hyper` directo (ya es dependencia) | Mantener. Ahorraría unas 10-20 crates a costa de enrutado propio (**supuesto**). |
| `tokio-tungstenite` | 53 (5) | Cliente WebSocket (exec, consola) | Sí en teoría: el marco WebSocket son unos 200 renglones | Mantener: bajo ahorro (5 exclusivas), riesgo de bugs de protocolo. |
| `ratatui` + `crossterm` | 50 (22) | `msks tui` | Sí (un TUI a mano con `termios`) | **Propuesta:** feature `tui` opcional como `gui`; ahorraría ~22 paquetes en el cliente. Pide OK (cambia el empaquetado por defecto). |
| `ssh-key` | 32 (7) | Leer la identidad `~/.ssh/id_*` y generar la propia sin `ssh-keygen` | No (parseo y cripto de claves) | Mantener. |
| `msks-images`: `tar`, `flate2`, `bzip2`, `xz2`, `ruzstd` | 46 (12-14) | Importar/crear imágenes `.tar.zst` (nuestras) y `.tar.gz/.bz2/.xz` (originales) | `ruzstd`/`flate2` ya son Rust; `bzip2` y `xz2` enlazan **C** (libbz2, liblzma compilados con `cc`) | **Propuesta:** feature `legacy-formats` para `bzip2`/`xz2` (solo importaciones del original); pide OK. |
| `rusqlite` (SQLite embebido) | 49 (7) | Base de datos del demonio (esquema del original) | No: no reimplementar | Mantener. |
| `rustls`, `tokio-rustls`, `rcgen`, `rustls-pemfile` | ~30 | TLS del demonio y del interceptor; CA propia y certificados por host | No: cripto/TLS | Mantener. |
| `chrono` **y** `time` | — | Fechas: `chrono` en store/api, `time` por `rcgen` | Parcial: formatear fechas ISO a mano es corto | **Propuesta menor:** quitar `chrono` y usar solo `time` (o código propio) en `msks-store`/`msksd`. Sin medir el ahorro. |
| `clap` + `clap_complete` | 18+ | CLI y completado de shell | No conviene | Mantener. |
| `tracing` + `tracing-subscriber` (`env-filter`) | — | Registro; `env-filter` arrastra `regex` | Parcial | Mantener. |
| `tokio`, `hyper`, `hyper-util`, `http-body-util`, `bytes`, `futures-util` | base | Asincronía y HTTP | No | Mantener. |
| `serde`, `serde_json`, `serde_yaml_ng`, `thiserror`, `anyhow` | base | (De)serialización y errores | No | Mantener. |
| `sha2`, `hmac`, `hex`, `base64`, `getrandom` | pocas | Hash, HMAC de tokens, codificaciones | No (cripto) | Mantener. |
| `libc` | 1 | Llamadas al sistema (pty, vsock, termios, ioctl) | — | Mantener. |
| `iced`, `alacritty_terminal` (solo con `gui`) | ~350 | La ventana de escritorio | No | Ya son opcionales (`--features gui`). |
| `msks-guestd` | 16 en total | Agente del guest: solo `libc`, `serde_json`, `tar` (vía `msks-agent-proto`) | — | Ya es mínimo y estático. |

Cripto, TLS, SQLite y cloud-hypervisor: **no se reimplementan** (tu criterio).

## Resumen de lo que propongo, ordenado por ahorro/riesgo

Ninguna se ha hecho; cada una necesita tu OK porque cambia empaquetado o
requisitos:

1. `mkisofs` fuera de los requisitos (ISO propio): quita un paquete del host.
2. Feature `tui` opcional: ~22 paquetes menos en el cliente por defecto.
3. Feature `legacy-formats` para `bzip2`/`xz2`: quita dos librerías C del build.
4. `ip` → ioctl propios (con `/proc/net/route` para la interfaz de salida).
5. `chrono` o `time`, una sola.
6. Quitar `openssh-client` (y `sudo`) de la imagen `dev`.
7. ~~Quitar el atajo `zstd` del host~~ — hecho (13/12).


## Notas de diseño de la tanda B (13/12, OK del usuario)

### `qemu-img` → `msks-images/src/qcow2.rs`

Usos reales (comprobado con grep): `info` (formato y tamaño virtual), `create -b`
(overlay qcow2 sobre la base), `resize` (solo crecer el overlay), `rebase` (al
importar un overlay), `convert -O raw -S 4k` (`template save`: aplanar overlay +
base). Plan: lector/escritor mínimo de qcow2 v2/v3 con `cluster_bits` cualquiera.
- `info`: cabecera + extensión de formato de backing. Cualquier otra cosa que no
  sea qcow2 se trata como raw (qemu-img distinguiría vmdk, vpc…: no se usan).
- `create`: cabecera v3, tabla de refcount, un bloque de refcount y L1 a cero
  (clústeres 0-3). Sin datos propios; es lo que hace qemu-img.
- `resize` (solo crecer): reescribe el tamaño en la cabecera y `l1_size` si cabe
  en los clústeres que ya ocupa L1 (un clúster de 64 KiB cubre 4 TiB). Si no
  cabe, error claro (no se reubica L1: exigiría crecer la tabla de refcount).
- `rebase`: solo cambia el nombre de backing y su formato (como `-u`). Si el
  backing viejo sigue en el host y su contenido (sha256) difiere de la base
  nueva, **se rechaza** en vez de fusionar diferencias como hacía `rebase`
  seguro: es un cambio de comportamiento, pero evita un disco corrupto.
- `convert`: lee L1/L2 recursivamente (backing qcow2 o raw), clústeres normales,
  de ceros y **comprimidos** (deflate y zstd con `flate2`/`ruzstd`, ya en el
  árbol); escribe raw disperso (salta bloques de 4 KiB a cero).
- Rechaza (error claro): imágenes cifradas, con snapshots internos, archivo de
  datos externo o L2 extendido.

Riesgos: un fallo de metadatos corrompe un disco. Mitigación: tests contra
`qemu-img check/info/convert` real (cuando exista en el host), sobre imágenes
hechas por qemu (incl. comprimidas) y por nosotros. Fuera de alcance: `check`.

### `ip` → hecho (`msks-net/src/link.rs`)

`tuntap add` (ioctl `TUNSETIFF` + `TUNSETPERSIST`), `addr add`, `link set up` y
`link del` (rtnetlink a mano, con `libc`) y la interfaz de salida desde
`/proc/net/route`. `MSKSD_IP_TOOL` queda como desvío opcional (vacío = código
propio; los tests con herramientas falsas lo usan). Comprobado contra `ip`
real dentro de `unshare -Urn` (dirección, up, del, doble del). **Sin probar**: el
`ioctl` de la tun (no hay `/dev/net/tun` aquí) ni que cloud-hypervisor abra el tap.

### `nft` (y `conntrack`) → NO se sustituye (inviable con seguridad)

Los rulesets de msks usan: hooks `nat`/`filter`, `iifname`/`oifname`, `ip saddr/daddr`
con máscaras, `tcp/udp dport/sport`, `ct state`, `masquerade`, `redirect`,
`reject with tcp reset`, `queue num`, y **conjuntos con timeout y claves
concatenadas** (`ipv4_addr . inet_service . inet_service`), con altas y bajas de
elementos en caliente. En netlink (`nf_tables`) cada regla es una lista de
expresiones (`payload`, `cmp`, `bitwise`, `lookup`, `ct`, `meta`, `nat`, `reject`,
`queue`) en registros, y los conjuntos concatenados exigen descriptores de campo y
relleno a 4 bytes. Calculo ≥1.500 líneas nuevas y el fallo típico no es un error
sino una regla que no casa: un cortafuegos **abierto sin avisar**. Se puede probar
en `unshare -Urn`, pero la superficie (y el riesgo de regresión en el modo
cerrado por defecto) no compensa quitar un paquete que todas las distros traen.
Recomendación: mantener `nft`; `conntrack` ya es opcional (solo avisa).
