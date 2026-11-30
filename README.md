# Capture Viewer

Visualizador nativo de baixa latência para placas de captura USB no Windows, escrito em **Rust**, **libmpv** (GPU OpenGL), **eframe/egui** e **WASAPI** dedicado.

Feito para jogar consoles (Nintendo Switch, PS5, PS2, retrô etc.) direto na tela do PC com latência mínima, sem precisar abrir OBS, sem WebView/Electron e usando apenas **um único arquivo `capture-viewer.exe`**.

---

## Principais diferenciais

- **Executável único (Standalone):** mantenha apenas `capture-viewer.exe` na Área de Trabalho — sem `.zip`, sem pasta solta e sem janela de console atrás.
- **Baixa latência em GPU (`libmpv`):** captura DirectShow com `profile=low-latency`, `untimed=yes`, `cache=no`, `demuxer-readahead-secs=0` e prioridade automática de pixel format `NV12 > YUY2 > MJPEG`. Zero conversão YUV→RGB na CPU.
- **Áudio WASAPI desacoplado (`cpal` + `ringbuf`):** thread dedicada com ring buffer lock-free (10–50 ms), controle de drift, volume até 150%, delay fino (`-20..+200 ms`) e **Reset instantâneo de áudio (`Ctrl+R`)** sem interromper o vídeo.
- **Interface limpa com tema do Windows (Claro/Escuro):** vídeo 100% limpo durante a jogatina; pressione `Tab` (ou `F1`) para abrir o HUD rápido + painel lateral slide-in animado.
- **Perfis por Console, Shaders GLSL e Overscan em GPU:** salve presets independentes (ex.: *Switch*, *PS2 Retrô*) com shaders **AMD CAS**, **FSR Upscale**, **CRT / Scanlines**, **Integer Scaling** (ou `.glsl` customizados), **Deinterlacing (`Bob` / `Yadif`)** e **Crop/Overscan (`Ctrl+Scroll`)**.
- **Replay Buffer opcional (Instant Replay — `F10`):** grava continuamente os últimos minutos (15s até 10 min) em **H.264 na GPU + AAC** via Windows Media Foundation nativo (sem `ffmpeg.exe` e com **custo zero** quando desligado), salvando clipes `.mp4` instantaneamente com remux lossless.
- **Extras para o dia a dia:** Wake Lock Win32 automático durante jogo, detecção de conexão/desconexão USB com reconexão progressiva, 3 modos de janela (`Janela`, `Tela Cheia em Janela`, `Tela Cheia`), **HUD de Telemetria (`F3`)**, **Screenshot PNG limpa (`F12`)**, **Gravação direta `.mkv` (`F9`, sem re-encode na CPU)** e **Título limpo para Discord**.

---

## Como usar (Modo Standalone)

1. Acesse a aba **Releases** deste repositório e baixe **apenas `capture-viewer.exe`**.
2. Coloque o `capture-viewer.exe` onde preferir (por exemplo, na sua Área de Trabalho) e abra com duplo clique.
3. **Na primeira abertura:**
   - Os shaders built-in (`cas_sharpen.glsl`, `fsr_upscale.glsl`, `crt_scanlines.glsl`) são extraídos automaticamente para `%LOCALAPPDATA%\capture-viewer\shaders\`.
   - A `libmpv-2.dll` é baixada automaticamente (com verificação de integridade SHA-256) para `%LOCALAPPDATA%\capture-viewer\runtime\libmpv-2.dll` e carregada na hora sem precisar reiniciar o aplicativo.
4. **Atualizações automáticas:** o app verifica silenciosamente novas versões publicadas no GitHub Releases. Quando houver atualização, basta abrir `Tab` → **Sistema & Atualizações** → **Baixar e Atualizar**.

### Onde os arquivos do aplicativo ficam salvos
- **Configuração (`config.json`):** por padrão em `%APPDATA%\capture-viewer\config.json` (ou modo portátil automático se existir um `config.json` ao lado do `.exe`).
- **Runtime & Shaders:** `%LOCALAPPDATA%\capture-viewer\runtime\` e `%LOCALAPPDATA%\capture-viewer\shaders\` (adicione seus próprios `.glsl` nessa pasta para aparecerem no seletor).
- **Screenshots, Gravações e Clipes:** `%USERPROFILE%\Pictures\CaptureViewer\`, `%USERPROFILE%\Videos\CaptureViewer\` e `%USERPROFILE%\Videos\CaptureViewer\Clips\` (customizáveis em `config.json`).
- **Log de diagnóstico (builds release):** `%LOCALAPPDATA%\capture-viewer\capture-viewer.log`.

---

## Atalhos de Teclado

| Atalho | Ação |
| :--- | :--- |
| `Tab` ou `F1` | Abre / fecha o HUD rápido e o painel de configurações |
| `Alt + Enter` ou `F11` | Alterna entre `Janela` e seu modo de tela cheia preferido (`Tela Cheia em Janela` ou `Tela Cheia`) |
| `Esc` | Fecha o painel `Tab` (se aberto) ou sai do modo Tela Cheia / Borderless |
| `A` | Alterna proporção de vídeo (`Auto` → `16:9` → `4:3` → `Stretch`) |
| `M` | Muta / desmuta o áudio WASAPI (rampa suave sem estalos) |
| `↑` / `↓` | Aumenta / diminui o volume (`±5%`, até `150%`) |
| `[` / `]` | Ajusta o delay fino de áudio (`-10 ms` / `+10 ms`) |
| `Ctrl + R` | **Reset de Áudio** instantâneo (sem interromper o vídeo) |
| `R` | Reinicia vídeo e áudio imediatamente |
| `F5` | Reescaneia dispositivos DirectShow, WASAPI e shaders customizados |
| `F3` | Alterna o **HUD de Telemetria** (FPS, drops, buffer WASAPI) |
| `F9` | Inicia / para **Gravação direta** de vídeo em `.mkv` (`stream-record`) |
| `F10` | Salva **clipe `.mp4`** dos últimos minutos gravados no **Replay Buffer** |
| `F12` | Captura **Screenshot PNG limpa** (somente o frame do vídeo, sem HUD) |
| `Ctrl + T` | Alterna **Sempre no Topo** |
| `Ctrl + Scroll` | Ajusta **Crop / Overscan** em passos de `±0.5%` (com overlay fechado) |
| `Ctrl + 0` | Reseta **Crop / Overscan** para `0.0%` |

---

## Como compilar localmente (Windows)

### Pré-requisitos
- **Rust** estável com toolchain `x86_64-pc-windows-msvc`
- **Visual Studio Build Tools** (MSVC x64, incluindo `lib.exe`)
- Pacote **`mpv-dev-x86_64`** (versão x64 padrão sem `-v3` de [shinchiro/mpv-winbuild-cmake](https://github.com/shinchiro/mpv-winbuild-cmake/releases))

### Passos

1. Extraia o pacote `mpv-dev-x86_64-*.7z` em `vendor/mpv/` (pasta já ignorada pelo `.gitignore`).
2. Com o *Developer PowerShell for VS* (x64), gere o `vendor/mpv/mpv.lib`:
   ```powershell
   lib.exe /nologo /def:vendor\mpv\mpv.def /name:libmpv-2.dll /out:vendor\mpv\mpv.lib /machine:x64
   ```
   *(Se o pacote não trouxer `mpv.def`, extraia os símbolos `mpv_*` com `dumpbin /exports vendor\mpv\libmpv-2.dll` conforme automatizado em `.github/workflows/release.yml`.)*
3. Copie `libmpv-2.dll` para `target\debug\` (override local de desenvolvimento) ou deixe em `%LOCALAPPDATA%\capture-viewer\runtime\`.
4. Compile, teste ou execute:
   ```powershell
   # Opcional: definir caminho customizado de mpv.lib e repositório GitHub
   $env:MPV_LIB_DIR = "$PWD\vendor\mpv"
   $env:CAPTURE_VIEWER_REPO = "SEU_USUARIO/capture-viewer"

   # Listar placas DirectShow e dispositivos WASAPI detectados
   cargo run -- --list-devices

   # Rodar suíte de testes unitários
   cargo test

   # Abrir a interface gráfica em modo debug
   cargo run

   # Compilar binário standalone otimizado (sem janela de console)
   cargo build --release
   ```

---

## Como publicar uma nova versão (GitHub Releases)

O workflow [`.github/workflows/release.yml`](.github/workflows/release.yml) compila e publica os 4 assets soltos diretamente no GitHub Releases (sem `.zip`):
- `capture-viewer.exe`
- `libmpv-2.dll`
- `capture-viewer.exe.sha256`
- `libmpv-2.dll.sha256`

Além disso, o CI injeta `CAPTURE_VIEWER_REPO=${{ github.repository }}` automaticamente na compilação e valida que a tag coincide com `Cargo.toml`.

1. Atualize `version = "0.1.0"` em `Cargo.toml` (e, opcionalmente, o campo `repository` para seu `owner/repo` real).
2. Faça commit das alterações:
   ```powershell
   git add Cargo.toml Cargo.lock
   git commit -m "chore: release v0.1.0"
   git push origin main
   ```
3. Crie e envie a tag correspondente:
   ```powershell
   git tag v0.1.0
   git push origin v0.1.0
   ```
4. Aguarde a conclusão do workflow **Release Windows Standalone** na aba **Actions**. Você também pode testar o build manualmente sem publicar Release executando o workflow via **Run workflow** (`workflow_dispatch`).
