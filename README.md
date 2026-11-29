# RabbitControl Android Media (`TokenBoom/rabbitcontrol-android-media`)

RabbitControl 的 Android NDK / JNI 原生媒体与平台运行时桥接库（`librabbitcontrol_android.so`），与 [`TokenBoom/rabbitcontrol-apple-media`](https://github.com/TokenBoom/rabbitcontrol-apple-media) 对称。独立于 [`rabbitcontrol-core`](https://github.com/TokenBoom/rabbitcontrol-core)，通过 core 的平台注册接口（`PlatformMediaProvider` / `AudioBackendProvider` / `ClientPlatformHooks`）单向接入。

## 仓库职责

- **JNI 运行时桥接 (`src/lib.rs`, `src/runtime.rs`, `src/account.rs`)**：向 Kotlin 侧 `com.rabbitcontrol.android.session.Core` 暴露生命周期、账号、信令、会话及工具（文件/终端/端口映射）接口。
- **Android 硬件媒体桥接 (`src/ndk_media.rs`, `src/ndk_audio.rs`, `src/annexb.rs`, `src/host_android.rs`)**：MediaCodec 硬解零拷贝 Surface 渲染、AAudio/Oboe 音频、Host 采集/编码与无障碍输入事件桥接。
- **平台能力注入 (`src/platform_android.rs`)**：剪贴板同步、静默输入法与端侧运行时钩子。
- **ABI v2 契约**：保持 `[lib] name = "rabbitcontrol_android"`（产生产物 `librabbitcontrol_android.so`）及 ABI v2 JNI/JSON 签名兼容，支持已发布 APK 离线热更新原生内核。
- **16 KB ELF 页对齐**：`.cargo/config.toml` 默认注入 `-Wl,-z,max-page-size=16384`，满足 Android 15+/targetSdk 36 16 KB 页对齐要求。

## 本地开发与构建

默认从 GitHub `TokenBoom/rabbitcontrol-core` 按 `Cargo.toml` 钉住的 git tag 拉取核心库：

```sh
# 运行跨平台单元测试
cargo test --locked

# 代码格式与 Lint 检查
cargo fmt --all -- --check
RUSTFLAGS="-D warnings" cargo clippy --all-targets -- -D warnings

# 构建 arm64-v8a release .so（需安装 Android NDK 28.2.13676358 与 cargo-ndk）
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
cargo ndk -t arm64-v8a --platform 29 -o build-jni build --locked --release
```

## 发版与 `rabbitcontrol-core` 联动

- **核心仓自动联动（`repository_dispatch: rabbitcontrol-core-release`）**：`rabbitcontrol-core` 推送 `v*` tag 后会自动派发至此仓，钉住对应 tag 构建 `librabbitcontrol_android-arm64-v8a.so`、生成并签名 `core-manifest.json` / `core-manifest.json.sig` 与 `platform-android.json`，回传至 `TokenBoom/rabbitcontrol-core` Release 并触发 finalize。
- **本仓独立发布（`push v*` / `workflow_dispatch`）**：可直接推送 `v*` tag 或手动触发 `Release Android Native Runtime` workflow，在本仓 GitHub Release 发布签名产物。
- **必备 Secret**：本仓 Actions Secrets 需配置 `CORE_SIGNING_PRIVATE_KEY_PEM`（ECDSA P-256 私钥，与 `rabbitcontrol-android/app/core-signing-public.pem` 配对）；跨仓回传依赖组织级 Secrets `RELEASE_APP_ID` 与 `RELEASE_APP_PRIVATE_KEY`。
