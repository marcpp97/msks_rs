# Paridad de tests con el original

Inventario de los 153 ficheros `test_*.py` de `reference/msks-python/src/msks/tests/` (los otros 9 de las 162 entradas son ayudas: `conftest.py`, `fake_ch.py`, `netstubs.py`, `ext4tools.py`, `guestassets.py`, `testkeys.py`, `agefixtures/`, `devenv.lock` y `test_smoke/`, que solo corre con un guest real).

Fuente de verdad: [`test-parity.tsv`](test-parity.tsv) (columnas `pyfile pytests class note rust`). `scripts/parity-run.sh` la lee, ejecuta los tests Rust mapeados y da pasa/falla/falta por fichero.

**Cómo leerlo.** «Cubierto» significa que hay tests Rust mapeados a ese fichero, no que tengan los mismos casos: el original tiene ≈2911 tests en los ficheros aplicables y Rust bastantes menos. No se ejecutó la suite de Python contra el demonio Rust; los resultados de Python están en `PLAN-RUST.md` (sección «Comparación con Python»). El mapa se hizo leyendo los nombres y las cabeceras de los ficheros, no caso por caso.

## Resumen

| clase | ficheros | tests Python |
|---|---|---|
| aplicable | 69 | 2911 |
| interno, N/A | 22 | 229 |
| fuera de alcance | 62 | 2243 |

Aplicables con tests Rust mapeados: **69 de 69**; sin ninguno («falta»): **0**.

## Divergencias conocidas (descubiertas al escribir los tests)

- `test_proxy_api::test_create_forward_on_stopped_workspace`: el original responde `listening` para un `-L` en un workspace parado; `msksd` responde `failed` con motivo («no running network»), porque marca el destino por la dirección del guest y no por un holder ssh. El test Rust `parity_proxy_api_create_forward_on_a_stopped_workspace` afirma la conducta de Rust, no la de Python.
- `msks proxy add`: antes aceptaba menos formas que el original (sin IPv6 entre corchetes, sin rango de puertos, enviaba siempre `target_host`). Ahora sigue su gramática y sus mensajes; un destino `localhost`/`127.0.0.1` no viaja en el cuerpo.
- `create` valida kernel/rootfs en el orden del original: un kernel sin imagen da 400 «…required» tras resolver el par. `user_data` en blanco da 400 «user_data is empty» y más de 65536 caracteres, 422. `ssh_pubkey` se valida como en el original (etiqueta, base64, nombre de algoritmo del blob) con sus mismos mensajes.
- `test_tls`: `msksd` no tiene tests unitarios de `tls.rs`; solo lo cubre el e2e `tls_with_bearer_tokens` (TLS + Bearer). TOFU y material de certificados no están probados caso a caso.
- `test_home_volume_api`: el e2e de export/import del home por API (`workspace_bundle_and_client_config`) está `#[ignore]` porque el suelo del home es 2 GiB; el área solo se ejercita con los tests unitarios de `bundle`. Cobertura parcial hasta tener un suelo configurable.
- `agent-card` pasa a «fuera de alcance»: su texto describe la CLI de Python (códigos de salida 3–6 de `--json`) y portarlo sería funcionalidad nueva, pendiente de decisión. `client_tabular` está cubierto a nivel de módulo, pero la tabla no está conectada a ningún comando (espera decisión).

## Por fichero

| fichero Python | tests | clase | qué prueba / motivo | tests Rust (`paquete:destino:filtro`) |
|---|---|---|---|---|
| test_agecrypto.py | 63 | aplicable | cifrado age | `msks-age:lib:` |
| test_agent_card.py | 8 | fuera de alcance | CLI `agent-card`: su texto describe la CLI de Python (codigos de salida de --json 3-6); portarlo seria funcionalidad nueva, pendiente de decision | — |
| test_api.py | 173 | aplicable | API HTTP workspaces/tokens/imagenes | `msks:e2e:`, `msks-store:lib:store::` |
| test_bootstrap_wrappers.py | 13 | interno, N/A | scripts de arranque del repo Python | — |
| test_boundary.py | 3 | interno, N/A | frontera de imports Python cliente/servidor | — |
| test_bridge.py | 21 | fuera de alcance | bridge websocket, omitido a proposito | — |
| test_bridge_api.py | 9 | fuera de alcance | bridge websocket, omitido a proposito | — |
| test_client_bridge.py | 35 | fuera de alcance | bridge websocket, omitido a proposito | — |
| test_client_cli.py | 303 | aplicable | CLI: superficie de ordenes | `msks:e2e:`, `msks:bins:` |
| test_client_config.py | 111 | aplicable | config YAML del cliente | `msks:bins:config::` |
| test_client_console.py | 44 | aplicable | cliente de consola | `msks:bins:term::` |
| test_client_deps.py | 3 | interno, N/A | pins de dependencias Python | — |
| test_client_dictate.py | 33 | fuera de alcance | dictado, fuera de alcance | — |
| test_client_forward.py | 37 | aplicable | cliente forward | `msksd:bins:forward::` |
| test_client_gui.py | 19 | fuera de alcance | GUI Qt; la GUI Rust usa iced | — |
| test_client_proxies.py | 15 | aplicable | ordenes proxy: gramatica -L/-R y cuerpo del add | `msks:bins:proxy_spec_tests` |
| test_client_reinvoke.py | 12 | interno, N/A | re-invocacion del proceso Python | — |
| test_client_rsync.py | 33 | aplicable | `msks cp` por el agente (sin rsync) | `msks:e2e:shell_runs_commands_through_the_guest_agent::` |
| test_client_screenshot.py | 80 | fuera de alcance | screenshot, diferido (necesita pantalla) | — |
| test_client_ssh.py | 118 | aplicable | msks ssh | `msks:bins:ssh::` |
| test_client_sshsessions.py | 31 | aplicable | registros de sesiones ssh | `msks:bins:sshsessions::` |
| test_client_stdio.py | 5 | interno, N/A | escritura stdout EAGAIN de Python | — |
| test_client_tabular.py | 8 | aplicable | salida en tabla (conectado al cliente) | `msks:bins:tabular::` |
| test_client_transfer.py | 25 | aplicable | export/import de workspace | `msks:bins:bundle::` |
| test_client_unlock.py | 28 | aplicable | flujo de unlock de secretos | `msks:bins:secret::` |
| test_clone_api.py | 24 | aplicable | API de clonado | `msks:e2e:parity_clone` |
| test_config.py | 103 | aplicable | config YAML del demonio | `msks-core:lib:config::` |
| test_conformance.py | 42 | aplicable | image check | `msks:e2e:image_check` |
| test_consent_coordinator.py | 36 | aplicable | motor de consentimiento | `msksd:bins:consent::` |
| test_consent_page.py | 91 | fuera de alcance | pagina web de consentimiento, no portada | — |
| test_consent_specs.py | 12 | aplicable | gramatica de la lista permitida | `msks-core:lib:egress::` |
| test_consent_tui.py | 22 | fuera de alcance | TUI de consentimiento, no portada (`msks egress` decide) | `msks:bins:egress::` |
| test_consent_tui_helpers.py | 17 | fuera de alcance | TUI de consentimiento, no portada | — |
| test_console_api.py | 12 | aplicable | websocket de consola | `msks:e2e:parity_console` |
| test_cut_release.py | 5 | interno, N/A | script de release del repo Python | — |
| test_decide_app.py | 46 | fuera de alcance | app decider independiente, no portada | — |
| test_deciders.py | 2 | aplicable | registro de deciders | `msksd:bins:events::` |
| test_dns_gate.py | 17 | aplicable | puerta DNS y cache de nombres | `msks-net:lib:names::`, `msks-net:lib:consent::` |
| test_dnsmsg.py | 16 | aplicable | codec DNS | `msks-net:lib:dnsmsg::` |
| test_doctor.py | 126 | aplicable | msksd doctor | `msksd:bins:host::` |
| test_egress_api.py | 29 | aplicable | API de egress | `msks:e2e:egress` |
| test_egress_consent_model.py | 25 | aplicable | tabla egress_consent | `msks-store:lib:consent::` |
| test_events_watcher.py | 37 | aplicable | hub de eventos | `msksd:bins:events::` |
| test_forward_api.py | 20 | aplicable | websocket forward | `msks:e2e:parity_forward` |
| test_fsdaemons.py | 60 | aplicable | virtiofsd por share | `msks-vmm:lib:fsproc::` |
| test_fuzz_egress_reap.py | 31 | interno, N/A | higiene de procesos del fuzzer Python | — |
| test_guestassets.py | 49 | interno, N/A | descubrimiento de assets construidos con Nix | — |
| test_gui_arrival.py | 15 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_bridge.py | 10 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_connection.py | 19 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_consent.py | 7 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_consentpanel.py | 22 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_create.py | 25 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_data.py | 15 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_decider.py | 8 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_detail.py | 3 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_dialogs.py | 6 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_dictatepill.py | 31 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_dictation.py | 26 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_edit.py | 15 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_edittab.py | 29 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_egress.py | 53 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_egressaudit.py | 18 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_events.py | 4 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_feed.py | 12 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_forms.py | 10 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_ghostty.py | 14 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_imagerows.py | 13 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_images.py | 78 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_interrupt.py | 2 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_menubar.py | 5 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_mounts.py | 23 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_proxies.py | 20 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_rows.py | 16 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_scheme.py | 13 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_secretrows.py | 20 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_secrets.py | 74 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_settingspage.py | 49 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_shelldrag.py | 74 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_shells.py | 86 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_shortcut.py | 29 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_tabs.py | 9 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_tabstyle.py | 6 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_terminal.py | 179 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_terminalonly.py | 28 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_termsession.py | 17 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_tints.py | 4 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_unlock.py | 15 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_workspace.py | 55 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_workspaces.py | 61 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_gui_zoom.py | 12 | fuera de alcance | GUI Qt/PySide; la GUI Rust usa iced (tests propios en gui.rs) | — |
| test_hermetic_resolution.py | 6 | interno, N/A | guardas de sockets de la suite Python | — |
| test_home_volume_api.py | 23 | aplicable | export/import del home por API | `msks:e2e:bundle`, `msks:bins:bundle::` |
| test_hostsetup.py | 155 | aplicable | msksd setup (Debian) | `msksd:bins:host::` |
| test_hostsetup_fedora.py | 10 | aplicable | msksd setup (Fedora) | `msksd:bins:fedora_setup` |
| test_hostsetup_macos.py | 150 | fuera de alcance | macOS fuera de alcance | — |
| test_hostsetup_macos_acceptance.py | 9 | fuera de alcance | macOS fuera de alcance | — |
| test_hostshares.py | 25 | aplicable | puertas de shares del host | `msks-core:lib:mounts::` |
| test_identity.py | 47 | aplicable | identidad minteada y semilla | `msks-vmm:lib:seed::` |
| test_imagestore.py | 110 | aplicable | catalogo de imagenes | `msks-images:lib:` |
| test_import_graph.py | 6 | interno, N/A | grafo de imports Python | — |
| test_interceptor_ca.py | 6 | aplicable | CA del interceptor | `msksd:bins:interceptor::` |
| test_interceptor_egress.py | 26 | aplicable | puerta de egress web | `msksd:bins:interceptor::` |
| test_interceptor_engine.py | 47 | aplicable | decisiones del interceptor | `msksd:bins:interceptor::` |
| test_interceptor_live.py | 4 | aplicable | interceptor en loopback | `msksd:bins:https_probe` |
| test_interceptor_manager.py | 28 | aplicable | manager del interceptor | `msksd:bins:interceptor::` |
| test_layering.py | 4 | interno, N/A | contrato de capas del paquete Python | — |
| test_lines_gate.py | 12 | interno, N/A | gate de longitud de modulos Python | — |
| test_llm.py | 86 | aplicable | proxy LLM | `msksd:bins:llm::`, `msksd:bins:llm_xlate::` |
| test_local_driver.py | 84 | aplicable | driver local contra cloud-hypervisor falso | `msks-vmm:lib:`, `msks-testkit:lifecycle:` |
| test_localsocket.py | 65 | aplicable | socket unix y credenciales de peer | `msks:e2e:unix_socket` |
| test_main.py | 16 | aplicable | entrada y config del servidor | `msks-core:lib:settings::` |
| test_main_tui.py | 310 | fuera de alcance | TUI Textual de Python; la TUI Rust es ratatui | `msks:bins:tui::` |
| test_migration_template.py | 2 | interno, N/A | plantilla de migraciones alembic | — |
| test_model.py | 57 | aplicable | modelo: CRUD, tokens, estado | `msks-store:lib:store::` |
| test_mounts.py | 46 | aplicable | mounts del host | `msks-core:lib:mounts::` |
| test_net_alloc.py | 6 | aplicable | direcciones /30 | `msks-net:lib:alloc::` |
| test_net_conntrack.py | 3 | aplicable | conntrack al revocar | `msks-net:lib:manager::` |
| test_net_dhcp.py | 14 | aplicable | DHCP | `msks-net:lib:dhcp::` |
| test_net_dns.py | 14 | aplicable | reenviador DNS | `msks-net:lib:dns::` |
| test_net_loopio.py | 6 | interno, N/A | ayudas de datagramas del event loop de Python | — |
| test_net_manager.py | 95 | aplicable | ciclo de vida del egress | `msks-net:lib:manager::` |
| test_net_nfq.py | 34 | aplicable | consumidor NFQUEUE | `msks-net:lib:flows::`, `msks-net:lib:nfq::` |
| test_net_nfqbind.py | 25 | aplicable | binding NFQUEUE | `msks-net:lib:nfq::` |
| test_net_nft.py | 38 | aplicable | reglas nft | `msks-net:lib:nft::` |
| test_net_taps.py | 4 | aplicable | taps con `ip` falso | `msks-net:lib:manager::` |
| test_owner_events.py | 4 | aplicable | eventos por dueño | `msksd:bins:events::` |
| test_owner_filter.py | 26 | aplicable | filtro por dueño | `msks-store:lib:owner_filter` |
| test_owner_secrets.py | 9 | aplicable | secretos por dueño | `msks:e2e:secrets` |
| test_persist.py | 46 | aplicable | overlay y home | `msks-testkit:lifecycle:` |
| test_pkg_mirror.py | 11 | interno, N/A | espejo nix del wheel Python | — |
| test_probe.py | 16 | aplicable | servicio probe | `msksd:bins:https_probe` |
| test_proxies.py | 26 | aplicable | proxies -L/-R | `msksd:bins:proxies::` |
| test_proxy_api.py | 17 | aplicable | API de proxies | `msks:e2e:parity_proxy_api` |
| test_pytest_timeout_config.py | 5 | interno, N/A | config de pytest | — |
| test_release_scripts.py | 9 | interno, N/A | scripts de release Python | — |
| test_reload.py | 10 | interno, N/A | watcher de recarga de desarrollo Python | — |
| test_rename_api.py | 18 | aplicable | renombrar por API | `msks:e2e:rename` |
| test_render_docs_screens.py | 18 | interno, N/A | render de pantallas de docs Python | — |
| test_root_stream_api.py | 19 | aplicable | export/import del root | `msks:e2e:root_import` |
| test_secretcache.py | 15 | aplicable | cache de plaintext | `msksd:bins:secrets::` |
| test_secretstore.py | 13 | aplicable | almacen de secretos | `msks-store:lib:secrets::` |
| test_settings.py | 45 | aplicable | settings y entorno | `msks-core:lib:settings::` |
| test_smoke_harness.py | 4 | interno, N/A | arnes smoke de Python | — |
| test_smoke_lane_triggers.py | 3 | interno, N/A | triggers CI de Python | — |
| test_storage.py | 16 | aplicable | capacidad del disco de estado | `msks-images:lib:storage::` |
| test_term_popup.py | 44 | fuera de alcance | lanzador tmux de consentimiento, no portado | — |
| test_tls.py | 17 | aplicable | material TLS y TOFU | `msks:e2e:tls_with_bearer` |
| test_tui_proxies.py | 41 | fuera de alcance | TUI Textual de Python | — |
| test_tui_secrets.py | 71 | fuera de alcance | TUI Textual de Python | — |
| test_ty_gate.py | 12 | interno, N/A | gate de tipos de Python | — |
| test_virtiofsd_as.py | 6 | aplicable | helper virtiofsd-as | `virtiofsd-as:` |
| test_wintitle.py | 7 | fuera de alcance | titulo de ventana de la GUI Qt | — |

## Adaptador de la suite de API del original (`scripts/py-api-adapter/`)

Ejecutado por coordinación sobre `637c0c6` (msksd + fake-ch reales): 123 ok / 155 fallos.

| Fichero | ok | fallos |
|---|---|---|
| test_api.py | 62 | 114 |
| test_clone_api.py | 8 | 16 |
| test_proxy_api.py | 10 | 7 |
| test_egress_api.py | 11 | 18 |
| test_forward_api.py | 20 | 0 |
| test_console_api.py | 12 | 0 |

Clasificación (leyendo los tests; **no** se han reejecutado tras el arreglo):

- **N/A, estado interno de Python** (mayoría): `stub.calls`, `stopping_workspaces`,
  `seen_specs`, `app.state`, `seed_workspace(app)` (filas creadas por el modelo, p. ej. sin
  clave ssh, que en Rust no pueden existir porque `create` la exige), monkeypatch de
  `api_mod.CMDLINE` / `storage.state_usage` (507 por «storage floor»), fallos inyectados en
  `StubMicrovm` (503/409/507), tests `daemon_exit_*` / `lifespan_exit_*`.
- **Divergencia real, arreglada**: `egress_allowlist` inválida en `create` daba 201; ahora 400
  con la entrada en `detail` (`parse_allowlist`). Test: `parity_create_refuses_bad_allowlist`.
- **Decisión conocida, no es fallo**: proxy `-L` sin guest en marcha da `failed` (el original
  `listening`).
- **Sin verificar**: redacción de mensajes de resize/home floor, y el 422 de los mints
  daemon-wide sobre filas sin clave (supuesto N/A por lo anterior).

Recuento esperado tras el arreglo: ≈124 ok (solo se espera que cambie
`test_create_refuses_unknown_mode_and_bad_specs`); estimación, no medido.
