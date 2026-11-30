# **SPEC — Capture Viewer (Rust \+ libmpv)**

## **Documento de Funcionalidades, Decisões de Arquitetura (ADRs) e Roteiro de Implementação para Antigravity**

---

# **1\. Visão Geral e Objetivos**

Aplicativo desktop nativo para Windows focado em jogar consoles e dispositivos externos através de placas de captura USB diretamente no monitor do PC, substituindo fluxos pesados como o OBS ou web apps baseados em navegador.

## **Princípios Não Negociáveis**

* **Plug & Play instantâneo:** Abrir o programa deve detectar automaticamente a última placa de captura utilizada e exibir imagem e som imediatamente, sem cenas, fontes ou menus intermediários.  
* **Latência mínima:** Eliminar filas de buffer, composição redundante de navegador e travamentos por sincronia forçada de áudio/vídeo.  
* **Qualidade real de imagem:** Negociar formatos sem compressão (NV12 / YUY2) sempre que o hardware permitir, com controle explícito de espaço de cor (Limited vs. Full Range) e pós-processamento exclusivamente na GPU.  
* **Offline-first e portátil:** Configuração local em JSON, zero telemetria, zero dependências de runtime pesado e distribuição em pacote portátil (`.exe` \+ `libmpv-2.dll`).

---

# **2\. Decisões de Arquitetura (ADRs)**

## **ADR-01: Motor de Captura e Renderização de Vídeo (libmpv)**

* **Decisão:** Utilizar `libmpv` (`libmpv-2.dll`) como motor de captura (via demuxer `dshow` do FFmpeg embutido) e renderização em GPU, integrado via bindings Rust (`libmpv2` com feature de renderização OpenGL).  
* **Justificativa:** O `libmpv` entrega suporte maduro a placas UVC diversas (USB 2.0 e 3.0), conversão de espaço de cor na GPU (BT.601/BT.709, Limited/Full), controles nativos de cor e suporte direto a shaders GLSL (FSR, CAS, CRT), reduzindo drasticamente a complexidade em comparação a escrever um pipeline Media Foundation \+ wgpu do zero.  
* **Alternativa descartada:** WebView / Chromium (`getUserMedia`), por forçar MJPEG, aplicar filtros de voz no áudio e adicionar latência de composição.

## **ADR-02: Interface Gráfica e Overlay (egui / eframe com backend glow)**

* **Decisão:** Usar `eframe` / `egui` rodando sobre OpenGL (`glow`) e renderizar o vídeo do `libmpv` diretamente em uma textura/FBO OpenGL compartilhada (`mpv_render_context`), desenhando a UI por cima no mesmo frame.  
* **Justificativa:** Evita bugs clássicos de sobreposição de janelas filhas Win32 (`--wid` airspace issue), permite HUD flutuante translúcido com auto-hide suave, mantém o binário pequeno e facilita a iteração rápida no Antigravity.

## **ADR-03: Pipeline de Áudio Dedicado e Desacoplado (WASAPI)**

* **Decisão:** Configurar o `libmpv` com `audio=no` e rodar o áudio da placa de captura em uma thread dedicada em Rust usando `cpal` (backend WASAPI do Windows) acoplado a um ring buffer lock-free (`ringbuf`) de baixa latência (alvo configurável entre 10 ms e 30 ms), enviando o som direto para o dispositivo de saída escolhido.  
* **Justificativa:** Placas USB frequentemente sofrem clock drift de áudio após horas de uso. Separar vídeo e áudio impede que o vídeo engasgue esperando o relógio de áudio e permite um comando de "Audio Reset" instantâneo (menos de 50 ms) sem piscar a imagem.

## **ADR-04: Descoberta de Dispositivos e Capacidades (DirectShow / Win32)**

* **Decisão:** Usar a crate oficial `windows` (APIs COM de DirectShow: `ICreateDevEnum`, `IAMStreamConfig`) para enumerar placas de captura, obter tanto o `FriendlyName` quanto o `DevicePath` (moniker alternativo `@device_pnp_...`) e listar apenas resoluções, taxas de quadros (FPS) e formatos de pixel (NV12, YUY2, MJPEG) realmente suportados pelo hardware.  
* **Justificativa:** Evita colisões quando há dois dispositivos chamados "USB Video" e garante que o comando enviado ao `dshow` do `libmpv` nunca falhe por parâmetros inválidos.

## **ADR-05: Perfil de Baixa Latência e Fidelidade de Cor no libmpv**

* **Decisão:** Configurar a sessão do `libmpv` com flags obrigatórias de tempo real:  
  * `profile=low-latency`  
  * `untimed=yes` (entrega o quadro mais recente assim que chega, sem fila de pacing)  
  * `cache=no` e `demuxer-readahead-secs=0`  
  * `audio=no` (áudio gerenciado pela thread WASAPI)  
  * `demuxer-lavf-format=dshow`  
  * `demuxer-lavf-o=video_size=<W>x<H>,framerate=<FPS>,pixel_format=<FMT>,rtbufsize=64M` (usar `vcodec=mjpeg` apenas quando o formato selecionado for MJPEG)  
  * `video-output-levels=full` ou `limited` (controlável pelo usuário)  
* **Prioridade automática de formato:** `NV12` \> `YUY2` \> `MJPEG` para a resolução/FPS selecionada (caindo para `MJPEG` automaticamente em placas USB 2.0 quando necessário para atingir 1080p60).

## **ADR-06: Persistência Local e Modo Portátil**

* **Decisão:** Persistir configurações e perfis de console em JSON (`serde` \+ `serde_json`). Se existir um arquivo `config.json` na mesma pasta do `.exe`, operar em modo portátil; caso contrário, salvar em `%APPDATA%/<app-name>/config.json`.

## **ADR-07: Automação de Build e Distribuição (GitHub Actions)**

* **Decisão:** Pipeline automatizado em `.github/workflows/release.yml` no runner `windows-latest`. Ao publicar uma tag `v*`, o workflow baixa os binários pré-compilados `mpv-dev-x86_64`, prepara `mpv.lib` para linkagem MSVC, executa `cargo build --release`, agrupa `<app>.exe`, `libmpv-2.dll` e a pasta `shaders/` em um `.zip` portátil e publica automaticamente no GitHub Releases.

---

# **3\. Arquitetura de Módulos e Estrutura do Repositório**

Organização recomendada do projeto Rust:

```
capture-viewer/
├── .agents/
│   └── rules/
│       └── architecture.md        # Regras curtas de contexto fixo para o Antigravity
├── .github/
│   └── workflows/
│       └── release.yml            # Build Windows MSVC + empacotamento .zip com libmpv-2.dll
├── shaders/
│   ├── cas_sharpen.glsl           # Nitidez AMD CAS para jogos 720p/1080p
│   ├── fsr_upscale.glsl           # Upscaling leve em GPU
│   └── crt_scanlines.glsl         # Filtro opcional para consoles retrô
├── src/
│   ├── main.rs                    # Entry point, setup de janela eframe e argumentos CLI
│   ├── app.rs                     # Estado principal, loop de render e coordenação dos módulos
│   ├── capture/
│   │   ├── mod.rs
│   │   ├── device_enum.rs         # Enumeração DirectShow (DevicePath, resoluções, FPS, pixel formats)
│   │   └── mpv_engine.rs          # Wrapper seguro do libmpv + OpenGL RenderContext (FBO)
│   ├── audio/
│   │   ├── mod.rs
│   │   ├── devices.rs             # Enumeração de entradas/saídas WASAPI via cpal
│   │   └── passthrough.rs         # Thread dedicada de captura -> ringbuf -> saída + Audio Reset
│   ├── ui/
│   │   ├── mod.rs
│   │   ├── hud.rs                 # Overlay flutuante com auto-hide (mouse/atalho)
│   │   ├── settings_drawer.rs     # Painel lateral de vídeo, cor, áudio, shaders e perfis
│   │   └── telemetry.rs           # Mini HUD opcional (FPS real, formato, latência de áudio)
│   ├── config/
│   │   ├── mod.rs
│   │   ├── schema.rs              # Structs de configuração global e perfis por console
│   │   └── storage.rs             # Leitura/escrita atômica em JSON (portátil ou %APPDATA%)
│   └── platform/
│       ├── mod.rs
│       ├── wakelock.rs            # Win32 SetThreadExecutionState (impede apagar monitor)
│       └── usb_monitor.rs         # Detecção de reconexão USB / queda de sinal
├── Cargo.toml
└── SPEC.md                        # Cópia de referência deste documento na raiz do repo
```

---

# **4\. Especificação de Funcionalidades**

## **Fase 1 — MVP Jogável (Essencial)**

* **Auto-Start inteligente:** Ao iniciar, carrega o último dispositivo de vídeo, formato e par de áudio salvos e inicia o vídeo direto sem cliques extras. Se o dispositivo não estiver conectado, exibe tela limpa aguardando conexão USB.  
* **Seleção real de formato:** Dropdowns dinâmicos exibindo apenas combinações válidas de Dispositivo, Resolução, FPS e Pixel Format (`NV12`, `YUY2`, `MJPEG`) lidas do driver.  
* **Ajustes de imagem em tempo real (GPU):** Sliders para Brilho, Contraste, Saturação, Gama e seletor de Color Range (`Auto`, `Full 0-255`, `Limited 16-235`), com botão "Resetar Cores".  
* **Pipeline de áudio WASAPI:** Seleção independente de dispositivo de entrada (placa) e saída (fone/caixa), controle de volume independente, Mute rápido, slider de tamanho do buffer (10 ms a 50 ms) e botão/atalho de **Reset Audio**.  
* **Controles de janela:** Tela cheia borderless (`Alt+Enter` / `F11`), modo "Sempre no Topo" (Always-on-Top), trava de proporção (`Auto`, `16:9`, `4:3`, `Stretch`) e ocultação automática do cursor e do HUD após 2 segundos sem movimento do mouse.  
* **Wake Lock:** Impede o Windows de desligar o monitor ou suspender enquanto o vídeo estiver ativo (ideal para jogar no controle sem mexer no mouse).

## **Fase 2 — Qualidade de Vida e Pós-Processamento**

* **Perfis por Console/Jogo:** Salvar e alternar presets completos (ex.: "Switch", "PS5", "PS2 Retrô") contendo resolução, cor, range, aspect ratio, shader e volume.  
* **Shaders GLSL nativos:** Seletor rápido de shaders em GPU (Desligado, AMD CAS Sharpening, FSR Upscale, CRT / Scanlines, Integer Scaling para pixel art).  
* **Auto-Reconnect e Reset de Stream:** Monitorar queda de frames ou mudança de resolução do console (ex.: menu 1080p abrindo jogo 720p) para reiniciar o stream automaticamente, além de atalho manual (`R`).  
* **Ajuste fino de Audio Delay:** Controle de offset de áudio (`+/- 10 ms`) para corrigir placas baratas que entregam som levemente fora de fase.  
* **Crop / Zoom rápido (Overscan):** Ajuste de corte das bordas (ou `Ctrl + Scroll`) para remover faixas pretas de jogos antigos.  
* **Telemetria discreta:** Overlay opcional no canto exibindo FPS real recebido, resolução/pixel format ativo, uso de buffer de áudio e frames descartados.  
* **Screenshot limpa (`F12`):** Salva o frame cru em PNG sem compressão na pasta configurada, sem capturar o HUD.

## **Fase 3 — Extras Opcionais**

* **Modo amigável para Discord:** Título de janela fixo e limpo sem bordas, facilitando o compartilhamento de tela com áudio direto sem eco.  
* **Gravação direta sem peso:** Acionar `stream-record` do `libmpv` para despejar o fluxo direto em disco sem re-encodar na CPU.  
* **Deinterlacing rápido (`bob` / `yadif`):** Toggle para consoles antigos operando em sinal entrelaçado (480i / 1080i).

---

# **5\. Mapa de Atalhos de Teclado (Hotkeys Padrão)**

| Atalho | Ação |
| :---- | :---- |
| `Tab` ou `F1` | Abrir / fechar painel de configurações |
| `Alt + Enter` ou `F11` | Alternar Fullscreen Borderless |
| `M` | Mutar / desmutar áudio |
| `Ctrl + R` | Reiniciar apenas a thread de áudio (corrige drift instantaneamente) |
| `R` | Reiniciar stream de vídeo e áudio (reconectar placa) |
| `F3` | Exibir / ocultar HUD de telemetria |
| `F12` | Capturar screenshot limpa em PNG |
| `Ctrl + T` | Alternar modo "Sempre no Topo" (Always-on-Top) |
| `Esc` | Fechar painel aberto ou sair do Fullscreen |

---

# **6\. Regras de Ouro e Restrições para o Agente (Antigravity Rules)**

Cole ou referencie estas regras em `.agents/rules/architecture.md` para evitar desvios durante o desenvolvimento:

1. **Nunca converter vídeo na CPU:** Toda conversão YUV para RGB, correção de gama/brilho/saturação e shaders devem ocorrer exclusivamente na GPU via `libmpv`.  
2. **Nunca travar a UI thread:** Operações de enumeração DirectShow, inicialização/reinício do `libmpv` e streaming de áudio devem rodar fora da thread principal de renderização da interface, comunicando-se por canais (`std::sync::mpsc` ou `crossbeam-channel`).  
3. **Respeitar o isolamento do áudio:** Nunca habilitar saída de áudio interna do `libmpv` no fluxo padrão; manter `audio=no` no `mpv` e gerenciar todo o áudio via `cpal` \+ `ringbuf`.  
4. **Falha limpa sem panic:** Desconectar a placa USB no meio da jogatina ou iniciar o app sem `libmpv-2.dll` / sem placa conectada nunca pode gerar `unwrap()` panic; exibir estado claro na UI com botão de tentar novamente.  
5. **Verificação incremental obrigatória:** Ao final de cada milestone, o código deve compilar sem erros (`cargo check` / `cargo test`) e entregar um executável testável antes de avançar para a próxima fatia.  
6. **Não introduzir webview, Electron ou servidores HTTP locais** para a interface ou streaming local.

---

# **7\. Roteiro de Implementação em Fatias Verticais (Milestones para Antigravity)**

Execute uma fatia por vez no Antigravity, validando com a sua placa física antes de seguir para a próxima:

## **Milestone 1 — Descoberta de Hardware (CLI de Validação)**

* **Objetivo:** Criar a estrutura do projeto Cargo e um subcomando/binário `--list-devices` que lista todas as placas DirectShow (com `FriendlyName`, `DevicePath`, resoluções, FPS e pixel formats) e todos os dispositivos de entrada/saída WASAPI.  
* **Critério de aceite:** Rodar no terminal e enxergar a placa de captura USB real com todas as suas resoluções e formatos listados corretamente.

## **Milestone 2 — Janela e Vídeo em Baixa Latência**

* **Objetivo:** Subir a janela `eframe` (OpenGL `glow`), inicializar `libmpv` com `RenderContext` em FBO e exibir o vídeo da placa escolhida com `profile=low-latency`, `untimed=yes` e `audio=no`. Adicionar `Alt+Enter` para Fullscreen Borderless.  
* **Critério de aceite:** Imagem da placa rodando fluida em 60 FPS na tela cheia, sem travar a janela ao redimensionar.

## **Milestone 3 — Pipeline de Áudio Dedicado (WASAPI)**

* **Objetivo:** Implementar o módulo `audio/passthrough.rs` com `cpal` \+ `ringbuf`, controle de volume, mute (`M`), escolha do dispositivo de saída e atalho de Audio Reset (`Ctrl+R`).  
* **Critério de aceite:** Jogar por 10 minutos sem atraso perceptível de som; pressionar `Ctrl+R` reinicia o áudio em menos de 100 ms sem congelar o vídeo.

## **Milestone 4 — HUD Flutuante, Cor em GPU, Wake Lock e Persistência**

* **Objetivo:** Implementar o painel lateral `egui` com auto-hide (2s), controles em tempo real de Brilho/Contraste/Saturação/Gama/Color Range, seletor de resolução/FPS/pixel format, Wake Lock Win32 e salvamento automático em `config.json` (com auto-start na próxima abertura).  
* **Critério de aceite:** Fechar e abrir o app carrega tudo automaticamente; ajustar cor/range muda a imagem instantaneamente sem reiniciar o stream.

## **Milestone 5 — Polimento, Shaders, Telemetria e CI/CD**

* **Objetivo:** Adicionar perfis por console, carregador de shaders `.glsl` (CAS/FSR/CRT), HUD de telemetria (`F3`), screenshot PNG (`F12`), auto-reconnect em perda de sinal e criar `.github/workflows/release.yml` para build automático do `.zip` portátil.  
* **Critério de aceite:** Criar uma tag `v0.1.0` no GitHub gera automaticamente o release portátil funcional para Windows.

