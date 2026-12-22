# Ponte

Streaming de tela de baixa latência para Linux, com encode/decode na GPU e
conexão P2P (Tailscale). Um servidor próprio cuida de contas, dispositivos,
amigos, presença e autorização de sessões; o vídeo nunca passa por ele.

## Instalação (Arch / CachyOS)

```bash
curl -fsSL https://raw.githubusercontent.com/Lucassimaog6/Ponte/main/install.sh | sh
```

Baixa o último release (binários compilados no Arch) para `~/.local/bin`, instala as
dependências que faltarem pelo pacman e cria o atalho "Ponte" no menu. Para fixar uma versão:
`PONTE_VERSION=v0.2.0 sh install.sh`.

**Atualizações:** a janela confere ao abrir (e a cada 6 h) se há release novo e mostra uma faixa
"Versão X disponível" com o botão **Atualizar**, que baixa, confere o sha256, troca os binários e
reabre a janela. Se estava compartilhando a tela, volta a compartilhar. Pela linha de comando:
`ponte update` (ou `ponte update --check` só para ver; `--force` reinstala). O serviço
`ponte-host`, se estiver rodando, é reiniciado na versão nova.

Compilando do código (precisa do Rust):

```bash
sudo pacman -S --needed clang pkgconf ffmpeg sdl3 libpipewire opus gtk4 libadwaita && cargo install --locked --git https://github.com/Lucassimaog6/Ponte ponte-cli ponte-gui && ~/.cargo/bin/ponte-gui --install-desktop
```

Precisa de Wayland com xdg-desktop-portal (KDE ou GNOME), PipeWire e GPU com VAAPI (AMD/Intel)
ou NVENC (NVIDIA, driver ≥ 610). Para os controles de Xbox no host, `/dev/uinput` precisa estar
liberado (o pacote `steam-devices` ou a Steam fazem isso).

Abra o **Ponte** no menu: entre com o endereço do servidor e seu nome de usuário, ligue
"Compartilhar a tela" no PC que vai ser acessado e clique em "Conectar" no outro. Na aba
Amigos, peça amizade pelo nome de usuário. Quando um amigo pede para conectar, aparece uma
notificação com Aceitar/Recusar.

Pela linha de comando, o equivalente:

```bash
ponte login --server http://meu-servidor:8095 --user ana   # uma vez por PC
ponte host                                                 # no PC que compartilha a tela
ponte connect pc-da-sala                                   # no outro PC (ou bia/pc-da-sala, de um amigo)
ponte friends add bia                                      # amizade; `ponte friends` lista
```

## Layout

| Caminho | O quê |
|---|---|
| `crates/protocol` | Cabeçalho de mídia UDP, mensagens de controle, signaling, ticket |
| `crates/crypto` | Chaves Ed25519 de dispositivo (também usadas como X25519 no Noise), tickets assinados |
| `crates/telemetry` | Logs (`tracing`), relógio monotônico, pasta de configuração |
| `crates/capture` | Portal ScreenCast + PipeWire, dmabuf |
| `crates/codec` | VAAPI (entrada/saída dmabuf) e NVENC/NVDEC, com escolha automática |
| `crates/transport` | UDP cifrado com Noise IK, FEC Reed-Solomon por frame, keyframe sob demanda |
| `crates/input` | Mapa de teclas HID→evdev, entrega confiável de teclas/botões, soltar tudo no fim |
| `crates/audio` | Captura/reprodução PipeWire + Opus de 5 ms (FFI para a libopus do sistema), jitter buffer |
| `apps/cli` | `ponte login` / `host` / `devices` / `connect` / `key` (o `host` com login é o serviço do PC) |
| `apps/viewer` | Janela do stream (SDL3 + OpenGL ES, decode VAAPI); binário de loopback |
| `apps/gui` | Janela GTK4/libadwaita: login, PCs, amigos e permissões, compartilhar a tela |
| `crates/client` | Conta no servidor e API REST (usado pela CLI e pela GUI) |
| `server` | axum + Postgres: contas, dispositivos, presença (WebSocket), tickets |
| `deploy` | Postgres de dev, compose do servidor, serviço systemd do host |

## Desenvolvimento

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
podman compose -f deploy/compose.dev.yml up -d   # Postgres local (porta 5433)
# sem podman-compose:
podman run -d --name ponte-postgres -e POSTGRES_USER=ponte -e POSTGRES_PASSWORD=ponte-dev \
  -e POSTGRES_DB=ponte -p 127.0.0.1:5433:5432 -v ponte-pg:/var/lib/postgresql/data docker.io/library/postgres:17
export DATABASE_URL=postgres://ponte:ponte-dev@127.0.0.1:5433/ponte
cargo test --workspace                           # com DATABASE_URL, roda também os testes do servidor
PONTE_LISTEN=127.0.0.1:8080 cargo run -p ponte-server
```

### Loopback local (Fase 1)

Captura → encode VAAPI → decode → janela, no mesmo PC. As estatísticas aparecem no título da
janela e no log a cada segundo; Esc sai.

```bash
cargo run --release -p ponte-viewer -- --loopback --source test --width 2560 --height 1440 --duration 8
cargo run --release -p ponte-viewer -- --loopback --source portal --codec h264 --cursor
```

Na primeira vez com `--source portal` o KDE pede para escolher o monitor; o token fica em
`~/.config/ponte/screencast-token` e as próximas execuções não perguntam mais.
`PONTE_FFMPEG_LOG=1` mostra os logs do FFmpeg; `PONTE_VAAPI_DEVICE` troca o render node.

**Zero-copy:** a tela chega do PipeWire como dmabuf e entra no encoder via DRM PRIME + `hwmap`
(sem upload). `PONTE_FORCE_SHM=1` força a cópia para a CPU. Do outro lado, a superfície decodificada
é exportada como dmabuf e importada no OpenGL ES via `EGL_EXT_image_dma_buf_import`, com
conversão NV12→RGB (BT.709) no shader. `--present cpu` volta a baixar o frame para a CPU, e
`--dump-frame arquivo.ppm` (só com `--present cpu`) grava um frame para diagnóstico.

Medições na RX 6650 XT (latência captura→tela, p50):

| Fonte | Codec | Caminho | Latência (p95) | Encode (upload) | Decode (export/download) |
|---|---|---|---|---|---|
| Padrão 1440p60 | HEVC | CPU (Fase 1) | 19,0 ms (20,1) | 9,9 ms (2,4) | 7,7 ms (7,5) |
| Padrão 1440p60 | HEVC | EGL | 11,7 ms (12,5) | 8,7 ms (1,6) | 2,9 ms (2,6) |
| Padrão 1440p60 | H.264 | CPU (Fase 1) | 16,1 ms (19,5) | 8,9 ms (1,8) | 6,1 ms (6,0) |
| Padrão 1440p60 | H.264 | EGL | 10,6 ms (11,2) | 8,4 ms (1,5) | 2,1 ms (1,9) |
| Tela 1080p60 | H.264 | SHM + CPU (Fase 1) | 10,5 ms (12,6) | 5,4 ms (1,0) | 3,7 ms (3,5) |
| Tela 1080p60 | H.264 | dmabuf + CPU | 7,6 ms (8,6) | 3,8 ms (0,2) | 3,6 ms (3,4) |
| Tela 1080p60 | H.264 | dmabuf + EGL | 5,5 ms (6,5) | 3,7 ms (0,2) | 1,6 ms (1,5) |
| Tela 1080p60 | HEVC | dmabuf + EGL | 5,6 ms (7,1) | 3,5 ms (0,2) | 2,1 ms (1,9) |

O padrão de teste nasce na CPU, então sempre paga o upload. O "export" restante é a espera pelo fim do
decode na GPU (o `vaExportSurfaceHandle` sincroniza a superfície), não uma cópia.

### Entre dois PCs (Fase 2)

Em cada PC, `ponte key` mostra a chave do dispositivo (criada em `~/.config/ponte/device.key`).
No host, autorize a chave do cliente com `--allow <chave>` ou uma linha em
`~/.config/ponte/authorized_clients`:

```bash
# no host
cargo run --release -p ponte-cli -- host --allow <chave-do-cliente>
# no cliente
cargo run --release -p ponte-cli -- connect <ip-ou-nome-tailscale> --host-key <chave-do-host>
```

O host escuta em UDP 47900. O handshake é Noise IK com as chaves dos dispositivos, e o host só
aceita chaves autorizadas, mais a própria (para testes no mesmo PC). Cada frame é dividido em
shards de até 1152 bytes com 20% de paridade Reed-Solomon (`--fec`). Se um frame não puder ser
reconstruído, o cliente descarta os P-frames seguintes e pede um keyframe, sem esperar o próximo
GOP. As estatísticas de rede (RTT, frames recuperados pela paridade, perdas, pedidos de keyframe)
aparecem no log a cada segundo, com um resumo `REDE` no fim. A latência mostrada é de ponta a
ponta: o relógio do host é sincronizado pelo ping de menor RTT.

`PONTE_SIM_LOSS=0.02` descarta 2% dos pacotes enviados, para testar sem `tc netem`.
Medições no mesmo PC pelo IP do Tailscale, 1080p60, 10 s:

| Fonte | Perda simulada | Latência p50 (p95) | Recuperados por FEC | Perdidos | Recuperação por keyframe |
|---|---|---|---|---|---|
| Tela real, HEVC | 0% | 5,8 ms (7,3) | 0 | 0 | — |
| Tela real, HEVC | 2% | 5,8 ms (7,1) | 188 | 0 | — |
| Padrão, H.264 | 2% | 7,3 ms (8,6) | 225 | 0 | — |
| Padrão, H.264 | 5% | 7,7 ms (9,3) | 415 | 4 | p50 17 ms, máx 18 ms |
| Padrão, H.264 | 10% | 7,5 ms (8,8) | 481 | 34 | p50 17 ms, máx 51 ms |

Falta medir entre dois PCs de verdade (RTT do Tailscale, rajadas de keyframe atravessando a rede).

### GPUs NVIDIA (Fase 4)

O backend é escolhido sozinho: com driver NVIDIA carregado (`/proc/driver/nvidia`), tenta
NVENC/NVDEC primeiro; senão, VAAPI. `PONTE_GPU=vaapi|nvidia` força um deles. O `ponte host`
testa os encoders ao iniciar e mostra o que achou (ex.: `Encoders: [(Hevc, Nvidia), (H264, Nvidia)]`).

- **Host NVIDIA:** `hevc_nvenc`/`h264_nvenc` com preset `p1`, `tune=ull`, CBR, sem B-frames e
  sem lookahead. A captura vem em SHM (memória da CPU) e o próprio NVENC copia para a GPU e
  converte para YUV. A importação de dmabuf no CUDA, sem essa cópia, fica para depois.
- **Cliente NVIDIA:** NVDEC (hwaccel CUDA) e cópia do frame para a CPU antes do OpenGL. Se o
  VAAPI for usado (com `libva-nvidia-driver`) e a importação do dmabuf no EGL falhar, o viewer
  passa a copiar pela CPU sem derrubar o stream.
- `cargo test -p ponte-codec` roda `round_trip_on_nvidia` (NVENC → NVDEC) quando há CUDA; sem
  CUDA o teste é pulado.

Ainda não testado numa GPU NVIDIA de verdade.

### Controle remoto e áudio (Fase 3)

Por padrão o `ponte connect` controla o PC remoto e toca o áudio dele.

- **Teclado e mouse:** o host abre uma sessão RemoteDesktop do portal, com o screencast dentro,
  e injeta os eventos com `Notify*`. Na primeira vez o KDE do host mostra um diálogo pedindo tela
  **e** controle. O token fica em `~/.config/ponte/remote-desktop-token`.
- **Mouse absoluto (padrão):** a posição dentro do vídeo vira posição na tela remota.
  **Ctrl+Alt+Shift+M** troca para o mouse relativo, travado na janela, bom para jogos.
  **Ctrl+Alt+Shift+Q** fecha a janela. Esc e os demais atalhos vão para o PC remoto.
- **Entrega de teclas e cliques:** teclas, botões e rolagem têm número de sequência,
  confirmação (`InputAck`) e reenvio, para nenhuma tecla ficar presa. O movimento do mouse vai
  sem garantia, porque o próximo substitui o perdido. Ao perder o foco, o cliente solta tudo;
  quando a sessão acaba, o host também solta tudo o que ficou pressionado.
- **Controles (Xbox, PlayStation etc.):** o cliente lê os controles pelo SDL3, que põe todos no
  layout de Xbox. O host cria um "Microsoft X-Box 360 pad" virtual por controle (até 4), via
  uinput, com o mesmo vendor/product do driver `xpad` (045e:028e); jogos e Steam o reconhecem
  sem configurar nada. Botões vão com entrega garantida; os analógicos vão como estado completo
  a cada mudança. A vibração pedida pelo jogo volta para o controle real. O host precisa de
  escrita em `/dev/uinput`; a regra udev `steam-devices` costuma liberar para o usuário logado.
  Os controles virtuais têm "(Ponte)" no nome, e o cliente os ignora, para não entrar em loop
  quando host e cliente rodam no mesmo PC. `cargo test -p ponte-input -- --ignored` cria um
  controle de verdade e testa a vibração.
- **Áudio:** o host grava o monitor da saída padrão (o que está tocando) e manda Opus CELT de
  5 ms (160 kbps). O cliente toca com 10–40 ms na fila; se a fila passa disso, descarta o
  excesso. Pacote perdido vira PLC (ocultação de perda) do Opus.
- **Flags:** `--view-only` e `--no-audio` existem no host e no cliente.
  `cargo test -p ponte-audio -- --ignored` testa a captura e a reprodução de verdade (a
  reprodução toca só silêncio).

Não rode host e cliente com áudio no mesmo PC: o host grava o que o cliente toca e vira
microfonia. Pela mesma razão, o mouse absoluto entra em loop com a própria janela.

Dependências de sistema (Arch/CachyOS): `ffmpeg pipewire libva sdl3 opus gtk4 libadwaita clang`.

### Servidor, contas e tickets (Fase 5)

O servidor guarda contas, PCs e quem está online, e autoriza as sessões. O vídeo continua indo
direto entre os PCs.

```bash
# em cada PC (sem senha; a conta é criada no primeiro login):
ponte login --server http://meu-servidor:8095 --user ana
ponte host          # no PC que compartilha: fica online e aceita conexões
ponte devices       # lista os PCs da conta e quem está online
ponte connect pc-da-sala       # pelo nome: o servidor emite o ticket e informa o endereço
```

- **Contas:** login sem senha, só com o nome; a conta nasce no primeiro login. Quem protege é a
  rede: o servidor só escuta no Tailscale. O login devolve um token de acesso (15 min) e um de
  renovação (30 dias, trocado a cada uso; reusar um antigo falha). Só o SHA-256 dos tokens fica
  no banco.
- **Dispositivos:** no login, o PC cadastra a chave pública dele assinando o pedido com a chave
  privada (prova de posse). A mesma chave não entra em duas contas.
- **Presença:** o `ponte host` mantém um WebSocket com o servidor e reconecta sozinho. O
  servidor manda um desafio, que o PC assina, então só o token não basta para se passar pelo
  PC. O host anuncia o IP do Tailscale (e o da rede local) e avisa quando está em sessão.
- **Tickets:** `ponte connect <nome>` pede uma sessão. O servidor confere se os dois PCs são da
  conta e se o host está online, e assina um ticket (Ed25519, 60 s) com as duas chaves e as
  permissões. O cliente manda o ticket no handshake Noise. O host valida a assinatura com a
  chave do servidor, guardada no login, além das chaves e da validade. Sem ticket válido, só
  entra quem está no `authorized_clients`/`--allow`.
  As permissões do ticket (controle, áudio) valem na sessão.
- `ponte host --offline` ignora o servidor. Conectar por IP com `--host-key` continua funcionando.
- **Serviço:** `deploy/ponte-host.service` (systemd `--user`) roda o `ponte host` na sessão gráfica.
  O servidor tem `server/Dockerfile` e `deploy/compose.server.yml`; o deploy em produção fica
  para a Fase 7.
- **Configuração do servidor:** `DATABASE_URL`, `PONTE_LISTEN` e `PONTE_SERVER_KEY_FILE` (chave
  que assina os tickets, criada se não existir). Trocar essa chave exige refazer o login nos PCs.
- Amigos, pedidos de conexão com aceite e permissões por amigo chegam na Fase 6.

### Amigos e interface (Fase 6)

- **Amigos:** um pede amizade pelo nome de usuário e o outro aceita. Amigos veem os PCs um do
  outro, com presença, e podem pedir conexão.
- **Pedido de conexão:** ao conectar num PC de amigo, o servidor manda o pedido ao host, que
  mostra uma notificação com Aceitar/Recusar. O servidor espera até 45 s e só emite o ticket se o
  dono aceitar; só o próprio host pode responder pelos pedidos dele.
- **Permissões por amigo** (o dono escolhe): controlar (teclado, mouse e controles), ouvir o áudio
  e conectar sem perguntar. Elas vão no ticket, e o host as aplica na sessão.
- **GUI** (`ponte-gui`): roda `ponte host` como processo filho quando "Compartilhar a tela" está
  ligado e abre `ponte connect` ao clicar em "Conectar". A janela do stream continua sendo um
  processo à parte.
- Para testar a GUI sem abrir janela, dá para usar o backend Broadway do GTK:
  `gtk4-broadwayd :5 --port 8085 & GDK_BACKEND=broadway BROADWAY_DISPLAY=:5 ponte-gui` e abrir
  http://127.0.0.1:8085.
- O botão "Conectar" mostra o andamento (aprovação, conexão, reconexão). O log do último
  `ponte connect` aberto pela GUI fica em `~/.local/state/ponte/connect.log`.

### Rede instável (Fase 7)

- **Bitrate adaptativo:** o cliente manda a cada segundo os frames recebidos e perdidos, os shards
  recuperados pelo FEC e o RTT. O host responde com AIMD: corta 30% quando há perda acima de 2% ou
  quando o RTT sobe 25 ms acima do mínimo recente (fila se formando), e sobe 8% depois de 3 s
  limpos. Perda sem o RTT subir (Wi-Fi ruim) não derruba o bitrate abaixo de 40%, porque baixar
  não resolve esse caso. O NVENC muda o bitrate sem reabrir; o VAAPI reabre o encoder (alguns ms,
  com um keyframe). Para testar: `PONTE_SIM_LOSS=0.1 ponte host …` e procurar "ajuste de
  bitrate" no log.
- **Reconexão:** se o host passar 5 s em silêncio, o cliente tenta reconectar por até 60 s, com
  ticket novo e handshake novo, sem fechar a janela. O servidor não pede aprovação de novo para o
  mesmo par de PCs que teve uma sessão aprovada nos últimos 10 min.
- **Direto ou relay:** o cliente consulta `tailscale status --json` durante a sessão e avisa por
  onde os pacotes passam: direto (P2P) ou por um relay DERP, que funciona mas tem mais latência. A
  GUI mostra isso no botão do PC ("Conectado · direto" ou "Conectado · relay").

### Fora do Tailscale (Fase 8: não planejada)

ICE, STUN e TURN só seriam necessários para quem não tem Tailscale, e exigiriam expor o servidor
na internet. Como todos os PCs usam Tailscale, que já atravessa NAT e usa relay DERP quando
precisa, essa fase ficou de fora.

### Releases

Uma tag `vX.Y.Z`, igual à versão em `Cargo.toml`, dispara `.github/workflows/release.yml`. Ele
compila `ponte` e `ponte-gui` num container Arch e publica `ponte-x86_64-linux.tar.gz` (com
sha256) no release, e a imagem `ghcr.io/lucassimaog6/ponte-server:X.Y.Z` (e `:latest`).

```bash
# depois de subir a versão em Cargo.toml e fazer o commit:
git tag v0.2.0 && git push origin v0.2.0
```


