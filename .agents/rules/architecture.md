---
trigger: always_on
---

# Regras de Arquitetura — Capture Viewer

Este projeto é um aplicativo desktop nativo para Windows (offline-first e portátil) voltado a baixa latência para placas de captura USB, conforme especificado no `SPEC`.

## Stack Obrigatória

- **Linguagem e alvo:** Rust (edition 2021), binário nativo Windows MSVC distribuído como pacote portátil (`.exe` + `libmpv-2.dll` + `shaders/`).
- **Motor de vídeo e captura:** `libmpv2` (`libmpv-2.dll`) com OpenGL RenderContext (FBO compartilhado), captura via demuxer `dshow` com perfil de tempo real (`profile=low-latency`, `untimed=yes`, `cache=no`, `demuxer-readahead-secs=0`, `audio=no`), prioridade automática de pixel format `NV12 > YUY2 > MJPEG` e pós-processamento/shaders GLSL na GPU.
- **Interface gráfica e overlay:** `eframe` / `egui` com backend OpenGL (`glow`), renderizando o vídeo no FBO compartilhado e desenhando o HUD/overlay no mesmo frame (sem janela filha `--wid`).
- **Áudio desacoplado:** Pipeline WASAPI em thread dedicada via `cpal` + ring buffer lock-free (`ringbuf`) de baixa latência (10–30 ms), permitindo Audio Reset instantâneo sem interromper o vídeo.
- **Descoberta de hardware:** DirectShow COM via crate oficial `windows` (`ICreateDevEnum`, `IAMStreamConfig`), obtendo `FriendlyName`, `DevicePath` (`@device_pnp_...`) e combinações reais de resolução, FPS e pixel format suportadas pelo driver.
- **Configuração e persistência:** JSON via `serde` + `serde_json` com escrita atômica. Operar em modo portátil quando existir `config.json` ao lado do `.exe`; caso contrário, persistir em `%APPDATA%/capture-viewer/config.json`.

## Regras de Ouro (Não Negociáveis)

1. **Zero conversão de vídeo na CPU:** Execute toda conversão YUV para RGB, controle de brilho/contraste/saturação/gama/color range e shaders GLSL exclusivamente na GPU via `libmpv`.
2. **Nunca travar a UI thread:** Execute enumeração DirectShow, inicialização/reinício do `libmpv` e streaming de áudio fora da thread principal de renderização da interface, comunicando-se por canais (`std::sync::mpsc` ou `crossbeam-channel`).
3. **Manter `audio=no` no `libmpv`:** Nunca habilite a saída de áudio interna do `libmpv` no fluxo padrão; gerencie todo o áudio exclusivamente pela thread WASAPI dedicada (`cpal` + `ringbuf`).
4. **Falha limpa sem `unwrap()` panic:** Nunca use `unwrap()` ou `expect()` em operações sujeitas a falha de hardware, desconexão USB ou ausência de `libmpv-2.dll`. Propague erros de forma segura e apresente estado recuperável na UI com opção de tentar novamente.
5. **Verificação incremental obrigatória:** Execute e confirme `cargo check` (e `cargo test` quando aplicável) ao final de cada etapa/milestone antes de avançar para a próxima fatia.
6. **Proibido WebView, Electron ou servidor HTTP local:** Não introduza navegadores embutidos, Electron ou servidores HTTP locais para a interface ou streaming local.
