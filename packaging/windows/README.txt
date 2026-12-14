Tylos — Clean, Purpose-Built Rust Code Editor with Multi-Repo Git & Local AI Commit
=====================================================================================

Quick Start (Zero Setup):
1. Double-click `tylos.exe` to launch the GPU-accelerated editor.
2. Open any folder, `.code-workspace`, or `.sublime-project` file.
3. Press `Ctrl+P` for Quick Open, `Ctrl+Shift+P` for Command Palette,
   `Ctrl+Shift+F` for Project Search, and `Ctrl+Shift+G` for Multi-Repo Git.
4. Click `AI Commit` (`Ctrl+Alt+G`) to generate commit messages locally:
   - If Ollama is running on `127.0.0.1:11434`, Tylos uses it automatically.
   - Or place a Vulkan/CPU `llama-server.exe` in `runtime\` and download a GGUF
     model directly inside the Local AI panel (zero Ollama/CUDA install needed).

Configuration & Models:
- User settings & session: `%APPDATA%\Tylos\`
- Downloaded GGUF models: `%LOCALAPPDATA%\Tylos\models\`
