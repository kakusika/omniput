# Windows の Mica / Acrylic を CPU 描画で使えるか（2026-12-10 検証）

## 問い

omniput の GUI は Slint の `renderer-software`（winit バックエンド）で描いている。
この構成のまま、Windows 11 の DWM システムバックドロップ
（`DWMWA_SYSTEMBACKDROP_TYPE`: Mica / Acrylic / Mica Alt）をクライアント領域に出せるか。

## 結論

- **出せる。** CPU で描いた premultiplied BGRA を DirectComposition（DComp）経由で
  DWM に渡し、ウィンドウを `WS_EX_NOREDIRECTIONBITMAP` 付きで作れば、
  alpha 0 の画素から Mica / Acrylic が透けて見える。
- D3D11 デバイスを **WARP**（D3D の CPU 実装、Windows 標準搭載）で作れば、
  メモリ増は GDI ウィンドウ比で private +4 MB 程度。ハードウェアデバイスだと +30 MB 程度。
- 現状の Slint winit バックエンド（ソフトウェアレンダラ）のままでは出せない。理由は下記。

## なぜ今の構成では出ないか

- Slint の winit バックエンドのソフトウェアレンダラは softbuffer で画面に出す。
  softbuffer の画素形式は `0RGB`（上位 8 bit は 0 必須、`softbuffer-0.4.8/src/lib.rs:175`）で
  アルファを運べない。Windows では GDI の `BitBlt` でリダイレクションビットマップに描く。
- Slint 側もソフトウェアレンダラは `presentation_may_use_transparency() == false`。
- Windows では Slint は `background: transparent` から `with_transparent(true)` を自動では
  要求しない（macOS のみ。`i-slint-backend-winit-1.19.1/winitwindowadapter.rs:757`）。
- リダイレクションビットマップ経由では、`DwmExtendFrameIntoClientArea(-1)` をしても
  バックドロップはクライアント領域に届かない（検証で alpha 0 が真っ黒になった）。

GPU か CPU かは本質ではない。**DWM に渡る画素がアルファを持っているか**、
そして**リダイレクションビットマップを経由しないか**が本質。

## 検証方法

Slint / winit を使わない生 Win32 の最小プログラム（Rust, `windows` 0.62）で切り分けた。

DComp モードの手順:

1. `CreateWindowExW(WS_EX_NOREDIRECTIONBITMAP, ..., WS_OVERLAPPEDWINDOW, ...)`
2. `D3D11CreateDevice(None, HARDWARE または WARP, ..., D3D11_CREATE_DEVICE_BGRA_SUPPORT, ...)`
3. `IDXGIDevice` に cast → `DCompositionCreateDevice` → `CreateTargetForHwnd(hwnd, true)`
   → `CreateVisual` → `target.SetRoot(visual)`
4. `CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED)`
   → `visual.SetContent(surface)`
5. 描画ごと: `surface.BeginDraw::<ID3D11Texture2D>(None, &mut offset)`
   → `ctx.UpdateSubresource(tex, 0, box(offset, w, h), cpu_pixels, w * 4, 0)`
   → `EndDraw` → `dcomp.Commit()`
6. `DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE, 2/3/4)`、
   `DWMWA_USE_IMMERSIVE_DARK_MODE` で色味

GDI モード（比較用）: 通常ウィンドウ、`WM_PAINT` で 32bpp DIB を `BitBlt`、
`DwmExtendFrameIntoClientArea(-1)` を切替可能。

描いた絵: 背景 alpha 0、不透明の枠と赤い正方形、白黒の alpha ランプ（0〜255 の 9 段）、
半透明（alpha 160）のカード。

## 結果（作者の Windows 11 機、各 1 回）

| モード | 見た目 | private MB | working set MB |
|---|---|---|---|
| gdi | alpha 0 の部分が真っ黒。他は描画される | 4.2 | 17 |
| dcomp（ハードウェア） | 正常。バックドロップが透ける | 34 | 44 |
| dcomp（WARP） | dcomp と同じ | 8 | 25 |

- dcomp で `DwmExtendFrameIntoClientArea(-1)` を切り替えても変化なし。
  makepad PR #1190 の「バックドロップを当てると真っ白になる」は再現しなかった。不要な API。
- ハードウェアデバイスの +30 MB はおそらく GPU ドライバのユーザーモード部分。
  この方式は D3D に描画させず転送するだけなので、WARP で困る要素がほぼない。
  合成自体は DWM が実 GPU で行う。

## 未検証

- 他の機種: ハイブリッド GPU のノート（uno PR #24190 は GPU 間コピーでアルファが落ちると報告。
  ただし WARP では今回問題なし）、マルチモニタ、Windows のビルド差。
- 大きなウィンドウやアニメーションでの毎フレーム転送の CPU 負荷。
- 非アクティブ時はバックドロップが単色に戻る（mygo PR #63 の報告。今回は未観察）。
- `WS_EX_NOREDIRECTIONBITMAP` だと GDI の子ウィンドウが表示されなくなる（mygo の報告）。
  omniput-gui は子 HWND を持たないはずだが、muda のメニューバーなどを使うなら要確認。

## omniput に入れるなら

Slint の winit バックエンドは softbuffer に固定なので、自前の `slint::platform::Platform` と
`MinimalSoftwareWindow` で組む。overlay の Wayland 実装（`modules/overlay/src/wayland.rs`）と
同じ形で、出力先を wl_shm から DComp に変えるもの。winit 自体はライブラリとして使い続けられる。
失うもの・自前で持つものの洗い出しは未着手（IME、アクセシビリティ、ポップアップ、カーソルなど）。

**IME は自前でも持てない（Slint 1.19.1 時点）。** 公開 API の `slint::platform::WindowEvent` には
IME の変換中文字列（preedit）を渡すイベントがない（Pointer* / Key* / ScaleFactorChanged /
Resized / CloseRequested / WindowActiveChanged のみ）。winit バックエンドは内部 API
（`InternalKeyEvent` の `UpdateComposition` / `CommitComposition`、
`winitwindowadapter.rs:1672`）で渡している。IME の有効化や候補窓の位置も内部トレイトの
`input_method_request` 経由。自前 Platform では確定文字列しか渡せず、日本語入力の変換中表示が
壊れる。テキスト入力のある GUI では自前 Platform 案は事実上不可。

代替:

- Slint の winit バックエンドのまま GPU レンダラ（femtovg / skia）にする。uno PR #24190 は
  OpenGL / Vulkan でリダイレクションビットマップ経由でも Mica が出たと報告。IME 等は維持。
  メモリはハードウェア D3D の結果（+30 MB 程度）に近いと予想。未検証。
- 上流（Slint の winit バックエンド、または softbuffer）に、Windows でソフトウェアレンダラを
  DComp + WARP で出す経路を提案する。今回の検証結果が根拠になる。

## 方針（2026-12-10）

- mumeum は GPU 前提なので GPU レンダラで対応する。
- omniput は GPU を使う理由がないので、保留か上流パッチのどちらか。

## softbuffer の状況（2026-12-10 時点）

- `AlphaMode`（Opaque / Ignored / Premultiplied / Postmultiplied）と `Surface::configure` が
  main にマージ済み（https://github.com/rust-windowing/softbuffer/pull/321, 2026-03-05）。
  未リリース（最新は v0.4.8, 2025-12-13）。transparency issue #17 はこれで close。
- **Win32 は Premultiplied 未実装。** PR 作者曰く「できると思うがうまく動かせなかった。
  winit#2503 のようなものが要るかも」。今回の検証がちょうどこの穴の材料になる。
- 関連: pixel format API #98 / #317（open）。

## 確定: GDI + DwmEnableBlurBehindWindow で出る（2026-12-10 検証）

`--mode gdi` で `DwmEnableBlurBehindWindow`（空リージョン）をオンにすると、
alpha 0 の部分が真っ黒から Mica に変わり、半透明部分もバックドロップと正しく混ざった。
`DwmExtendFrameIntoClientArea` は影響なし。メモリは private 4 MB / working set 17 MB で
GDI のまま（増加なし）。実行中に切り替えても効く。
**D3D も DComp も `WS_EX_NOREDIRECTIONBITMAP` も不要。** 32bpp DIB を `BitBlt` するだけ。

### softbuffer main の Win32 がなぜ動かなかったか（推定）

- main の Win32 は Premultiplied の下地がすでにある（`BITMAPV5HEADER` の
  `bV5AlphaMask = 0xff000000`、`win32.rs:73`）が、`supports_alpha_mode` が
  `Opaque | Ignored` しか返さない（`// TODO: Support transparency.`）。
- 例 `examples/transparency.rs` は不透明でウィンドウを作り（`make_window(elwt, |w| w)`）、
  実行中に `window.set_transparent(..)` で切り替える。winit 0.30 の Windows では
  `set_transparent` はフラグを立てるだけで何もしない。`DwmEnableBlurBehindWindow` を呼ぶのは
  作成時に `with_transparent(true)` だった場合だけ（`platform_impl/windows/window.rs:1231`）。
  PR 作者が動かせなかったのはこれが原因と思われる（未確認）。
- 小さなバグ: `configure` はサイズが同じなら早期 return するので、alpha mode だけ変えても
  バッファ（alpha mask）が作り直されない。

### パッチの形

softbuffer:
1. `supports_alpha_mode` に `Premultiplied` を追加。
2. `configure` で alpha mode が変わったらバッファを作り直す。
3. `DwmEnableBlurBehindWindow` を誰が呼ぶか。案 A: softbuffer が `configure(Premultiplied)` で
   自分で呼ぶ（実行中の切替も効くので自己完結する。ただしウィンドウ側の状態に踏み込む）。
   案 B: 呼び出し側の責任として文書化（winit なら作成時の `with_transparent(true)`）。
   メンテナと相談。
4. `transparency.rs` 例が Windows で動くことを確認。

Slint（softbuffer リリース後）:
1. ソフトウェアレンダラで、背景が不透明でなければ `Premultiplied` で configure し、
   `presentation_may_use_transparency` を true に。ピクセル変換はすでにアルファを書いている
   （`renderer/sw.rs` の `From<PremultipliedRgbaColor> for SoftBufferPixel`）。
2. Windows でも背景から透過を要求（今は macOS のみ）。muda メニューバーの回避策と要整合。
   `WM_ERASEBKGND` で透明クリアする仕組みはすでにある。

omniput: 両方が入れば、`background: transparent` と
`with_winit_window_attributes_hook` の `with_system_backdrop` だけで済む。
自前 Platform 不要、IME もそのまま。

## （旧）未確定の仮説: GDI + DwmEnableBlurBehindWindow

上の GDI モードの検証は `DwmEnableBlurBehindWindow` を呼んでいなかった。winit の
`with_transparent(true)` は空リージョンでこれを呼び、DWM にリダイレクションビットマップの
アルファを使わせる（GL の透過や uno の OpenGL での Mica はこの経路のはず）。
これでバックドロップが出るなら、softbuffer の既存 GDI（`BitBlt`）経路のままアルファを
渡すだけで済み、D3D も `WS_EX_NOREDIRECTIONBITMAP` も不要になる（パッチが小さい）。
出ないなら softbuffer の Win32 を DComp 化する必要があり、ウィンドウ作成時の指定が要るので
Slint 側の変更も大きくなる。（下の「確定」節で検証済み。）

## 参考

- gpui #221: https://github.com/zed-industries/gpui/issues/221
- mygo PR #63: https://github.com/egoist/mygo/pull/63
- uno PR #24190: https://github.com/unoplatform/uno/pull/24190
- makepad PR #1190: https://github.com/makepad/makepad/pull/1190
- IDCompositionDevice::CreateVirtualSurface:
  https://learn.microsoft.com/en-us/windows/win32/api/dcomp/nf-dcomp-idcompositiondevice-createvirtualsurface
- 検証プログラムは削除済み（2026-12-11）。手順は上の「検証方法」節の通り。

## （取り消し済み）ローカルパッチ（2026-12-11）

**取り消した（同日、未 push のコミットを abandon）。** 下の追試で、パッチなしでも
`with_transparent(true)` で Mica が出て、不透明切替・リサイズも問題なしと確認したため。
以下は記録として残す。


上流への PR はしない（作者の方針）。omniput の `patches/` にパッチ済みクレートを置き、
ルート `Cargo.toml` の `[patch.crates-io]` で使う。`patches` は workspace の `exclude` と
treefmt の `global.excludes` に入れてある。変更したファイルには先頭に変更の旨と日付を記載
（Apache-2.0 §4(b) / GPL-3.0 §5(a)）。

- `patches/softbuffer`（0.4.8 ベース）: 公開 API に `AlphaMode { Opaque, Premultiplied }`、
  `Surface::{alpha_mode, supports_alpha_mode, set_alpha_mode}` を追加（名前は softbuffer main に
  合わせた）。Win32 のみ Premultiplied 対応で、モードに合わせて `DwmEnableBlurBehindWindow` を
  切り替える（案 A）。DIB は変更なし（`BitBlt` がアルファのバイトを運ぶ）。
  サーフェス作成時に無効化するが失敗は無視（best effort）。
- `patches/i-slint-backend-winit`（1.19.1 ベース）: `renderer/sw.rs` のみ。ウィンドウ背景が
  不透明でなければ Premultiplied、切替直後のフレームは全面再描画、
  `presentation_may_use_transparency` が Premultiplied 中は true（既存の WM_ERASEBKGND
  透明クリアが働く）。`with_transparent(true)` は不要。
- 落とし穴: blur behind の**無効化**に空リージョン + `DWM_BB_BLURREGION` を渡すと
  E_INVALIDARG（0x80070057）。無効化は `DWM_BB_ENABLE` のみ・リージョンなしで呼ぶ。

検証（作者の Windows 11 機）: 最小の Slint アプリ（`background: transparent` +
`with_system_backdrop`、削除済み）で Mica が透け、パッチ後の
omniput-gui（不透明背景）も従来どおり動作。

アプリ側で使うには: `.slint` で `background: transparent`（またはアルファ付きの色）、
`BackendSelector::with_winit_window_attributes_hook` で `with_system_backdrop(...)`。

パッチを外せる条件: softbuffer がアルファ対応をリリースし（main の `AlphaMode`）、Slint が
それを採用したとき。そのときは `patches/` と `[patch.crates-io]` を削除する。

## 追試: レンダラ別、`with_transparent(true)` + Mica（2026-12-11）

ウィンドウ作成時に `with_transparent(true)` と `with_system_backdrop(MainWindow)` を指定し、
`background: transparent` の Slint アプリで比較。

| 構成 | 結果 |
|---|---|
| femtovg-wgpu（パッチなし） | 背景が真っ黒。Mica 出ず |
| software（パッチなし） | Mica が出る |
| software（omniput のパッチあり） | Mica が出る |

- パッチなしの software でも出るのは、winit が作成時に blur behind を有効にし、Slint の
  ソフトウェアレンダラが正しいアルファを書き、softbuffer の `BitBlt` がそれを運ぶため。
  → Mica のためだけならローカルパッチは不要。
- femtovg-wgpu が黒い理由について、当初の「HWND 向けスワップチェーンを使うため」という推定は
  DX12 については誤り。下の「追試: skia」節を参照。

## 追試: skia（mumeum の構成）（2026-12-11）

検証アプリ `mica-probe`: Slint 1.19.1、`renderer-skia` + `unstable-wgpu-30` +
`unstable-winit-030`、`require_wgpu_30(Automatic(WGPUSettings::default()))`、hook で
`with_transparent(true)` + `with_system_backdrop(MainWindow)`、`background: transparent`。
レンダリング開始時に wgpu のアダプタ情報を表示。作者の Windows 11 機（AMD GPU）で実行。

| 構成 | 実際のバックエンド | 結果 |
|---|---|---|
| `WGPU_BACKEND` 未設定、枠あり / 枠なし（`no-frame`） | Dx12 | Mica が出る。半透明も混ざる |
| `WGPU_BACKEND=dx12`、枠あり / 枠なし | Dx12 | 同上 |
| `WGPU_BACKEND=vulkan`、枠あり / 枠なし | Dx12 | 同上 |
| 未設定、`with_transparent` なし（作成後に backdrop だけ） | Dx12 | 真っ黒 |

わかったこと:

- **skia は Windows では DX12 でしか動かない**（`vulkan` フィーチャーなしの場合）。
  `i-slint-renderer-skia-1.19.1/wgpu_30_surface.rs` の `Backend` は Windows では `Dx12` のみで、
  Vulkan は `skia_wgpu_vulkan`（Windows では `vulkan` フィーチャー必須）。`WGPU_BACKEND=vulkan`
  でも Dx12 になったのはこのため。
- Slint は Windows で DX12 の `presentation_system` を `DxgiFromVisual`（DirectComposition）に
  している（`i-slint-core-1.19.1/graphics/wgpu_30.rs` の `default_backend_options`）。この経路は
  `PreMultiplied` を提供し（`wgpu-hal-30.0.2/src/dx12/adapter.rs:1364`）、Slint の
  WM_ERASEBKGND 透明クリアもこの経路を想定している。だから skia ではそのまま Mica が出る。
- **透過はウィンドウ作成時に決まる。** skia レンダラは作成時の `window_attributes.transparent`
  だけを見てアルファモードを決める（`i-slint-backend-winit-1.19.1/renderer/skia.rs:225`）。
  Slint は Windows では背景色から透過を要求しない（macOS のみ）。DX12 は作成後にアルファ
  モードを変えられない（`set_transparent` は Dx12 で何もしない）。よって
  `BackendSelector::with_winit_window_attributes_hook` で `with_transparent(true)` が必須。
  omniput（software）のように作成後の `origiri_windows::backdrop::apply` だけでは黒くなる。
  backdrop を後で切るときは、アルファ付きのまま不透明色で塗る。
- 枠なしウィンドウでも Mica は出る。
- femtovg-wgpu が黒い理由（推定、未検証）: Slint の既定の `power_preference` は `None` で、
  wgpu はアダプタを並べ替えずに最初のもの（Windows では Vulkan が先）を使う。Vulkan の
  Win32 サーフェスは通常 `Opaque` しか提供しない。femtovg には skia のような DX12 限定がない。
  mumeum は skia なので関係しない。

検証アプリとビルド出力は削除済み。
