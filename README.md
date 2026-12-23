<p align="center">
  <img src="res/logo-header.svg" alt="RustDesk - Your remote desktop"><br>
  <a href="#raw-steps-to-build">Build</a> •
  <a href="#how-to-build-with-docker">Docker</a> •
  <a href="#file-structure">Structure</a> •
  <a href="#screenshots">Screenshots</a><br>
  [<a href="docs/README-UA.md">Українська</a>] | [<a href="docs/README-CS.md">česky</a>] | [<a href="docs/README-ZH.md">中文</a>] | [<a href="docs/README-HU.md">Magyar</a>] | [<a href="docs/README-ES.md">Español</a>] | [<a href="docs/README-FA.md">فارسی</a>] | [<a href="docs/README-FR.md">Français</a>] | [<a href="docs/README-DE.md">Deutsch</a>] | [<a href="docs/README-PL.md">Polski</a>] | [<a href="docs/README-ID.md">Indonesian</a>] | [<a href="docs/README-FI.md">Suomi</a>] | [<a href="docs/README-ML.md">മലയാളം</a>] | [<a href="docs/README-JP.md">日本語</a>] | [<a href="docs/README-NL.md">Nederlands</a>] | [<a href="docs/README-IT.md">Italiano</a>] | [<a href="docs/README-RU.md">Русский</a>] | [<a href="docs/README-PTPT.md">Português (Portugal)</a>] | [<a href="docs/README-PTBR.md">Português (Brasil)</a>] | [<a href="docs/README-EO.md">Esperanto</a>] | [<a href="docs/README-KR.md">한국어</a>] | [<a href="docs/README-AR.md">العربي</a>] | [<a href="docs/README-VN.md">Tiếng Việt</a>] | [<a href="docs/README-DA.md">Dansk</a>] | [<a href="docs/README-GR.md">Ελληνικά</a>] | [<a href="docs/README-TR.md">Türkçe</a>] | [<a href="docs/README-NO.md">Norsk</a>] | [<a href="docs/README-RO.md">Română</a>] | [<a href="docs/README-KA.md">ქართული</a>]<br>
  <b>We need your help to translate this README, <a href="https://github.com/rustdesk/rustdesk/tree/master/src/lang">RustDesk UI</a> and <a href="https://github.com/rustdesk/doc.rustdesk.com">RustDesk Doc</a> to your native language</b>
</p>

> [!Caution]
> **Misuse Disclaimer:** <br>
> The developers of RustDesk do not condone or support any unethical or illegal use of this software. Misuse, such as unauthorized access, control or invasion of privacy, is strictly against our guidelines. The authors are not responsible for any misuse of the application.


> **JerinteDesk**：远程会话里的质量监控面板怎么看，见文末 [质量监控面板说明](#质量监控面板说明)。

Chat with us: [Discord](https://discord.gg/nDceKgxnkV) | [Twitter](https://twitter.com/rustdesk) | [Reddit](https://www.reddit.com/r/rustdesk) | [YouTube](https://www.youtube.com/@rustdesk)

[![RustDesk Server Pro](https://img.shields.io/badge/RustDesk%20Server%20Pro-Advanced%20Features-blue)](https://rustdesk.com/pricing.html)

Yet another remote desktop solution, written in Rust. Works out of the box with no configuration required. You have full control of your data, with no concerns about security. You can use our rendezvous/relay server, [set up your own](https://rustdesk.com/server), or [write your own rendezvous/relay server](https://github.com/rustdesk/rustdesk-server-demo).

![image](https://user-images.githubusercontent.com/71636191/171661982-430285f0-2e12-4b1d-9957-4a58e375304d.png)

RustDesk welcomes contribution from everyone. See [CONTRIBUTING.md](docs/CONTRIBUTING.md) for help getting started.

[**FAQ**](https://github.com/rustdesk/rustdesk/wiki/FAQ)

[**BINARY DOWNLOAD**](https://github.com/rustdesk/rustdesk/releases)

[**NIGHTLY BUILD**](https://github.com/rustdesk/rustdesk/releases/tag/nightly)

[<img src="https://f-droid.org/badge/get-it-on.png"
    alt="Get it on F-Droid"
    height="80">](https://f-droid.org/en/packages/com.carriez.flutter_hbb)
[<img src="https://flathub.org/api/badge?svg&locale=en"
    alt="Get it on Flathub"
    height="80">](https://flathub.org/apps/com.rustdesk.RustDesk)

## Dependencies

Desktop versions use Flutter or Sciter (deprecated) for GUI. This tutorial is for Sciter only, since it is easier and more friendly to start. Check out our [CI](https://github.com/rustdesk/rustdesk/blob/master/.github/workflows/flutter-build.yml) for building the Flutter version.

Please download Sciter dynamic library yourself.

[Windows](https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.win/x64/sciter.dll) |
[Linux](https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.lnx/x64/libsciter-gtk.so) |
[macOS](https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.osx/libsciter.dylib)

## Raw Steps to build

- Prepare your Rust development env and C++ build env

- Install [vcpkg](https://github.com/microsoft/vcpkg), and set `VCPKG_ROOT` env variable correctly

  - Windows: vcpkg install libvpx:x64-windows-static libyuv:x64-windows-static opus:x64-windows-static aom:x64-windows-static
  - Linux/macOS: vcpkg install libvpx libyuv opus aom

- run `cargo run`

## [Build](https://rustdesk.com/docs/en/dev/build/)

## How to Build on Linux

### Ubuntu 18 (Debian 10)

```sh
sudo apt install -y zip g++ gcc git curl wget nasm yasm libgtk-3-dev clang libxcb-randr0-dev libxdo-dev \
        libxfixes-dev libxcb-shape0-dev libxcb-xfixes0-dev libasound2-dev libpulse-dev cmake make \
        libclang-dev ninja-build libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
```

### openSUSE Tumbleweed

```sh
sudo zypper install gcc-c++ git curl wget nasm yasm gcc gtk3-devel clang libxcb-devel libXfixes-devel cmake alsa-lib-devel gstreamer-devel gstreamer-plugins-base-devel xdotool-devel
```

### Fedora 28 (CentOS 8)

```sh
sudo yum -y install gcc-c++ git curl wget nasm yasm gcc gtk3-devel clang libxcb-devel libxdo-devel libXfixes-devel pulseaudio-libs-devel cmake alsa-lib-devel gstreamer1-devel gstreamer1-plugins-base-devel
```

### Arch (Manjaro)

```sh
sudo pacman -Syu --needed unzip git cmake gcc curl wget yasm nasm zip make pkg-config clang gtk3 xdotool libxcb libxfixes alsa-lib pipewire
```

### Install vcpkg

```sh
git clone https://github.com/microsoft/vcpkg
cd vcpkg
git checkout 2023.04.15
cd ..
vcpkg/bootstrap-vcpkg.sh
export VCPKG_ROOT=$HOME/vcpkg
vcpkg/vcpkg install libvpx libyuv opus aom
```

### Fix libvpx (For Fedora)

```sh
cd vcpkg/buildtrees/libvpx/src
cd *
./configure
sed -i 's/CFLAGS+=-I/CFLAGS+=-fPIC -I/g' Makefile
sed -i 's/CXXFLAGS+=-I/CXXFLAGS+=-fPIC -I/g' Makefile
make
cp libvpx.a $HOME/vcpkg/installed/x64-linux/lib/
cd
```

### Build

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source $HOME/.cargo/env
git clone --recurse-submodules https://github.com/rustdesk/rustdesk
cd rustdesk
mkdir -p target/debug
wget https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.lnx/x64/libsciter-gtk.so
mv libsciter-gtk.so target/debug
VCPKG_ROOT=$HOME/vcpkg cargo run
```

## How to build with Docker

Begin by cloning the repository and building the Docker container:

```sh
git clone https://github.com/rustdesk/rustdesk
cd rustdesk
git submodule update --init --recursive
docker build -t "rustdesk-builder" .
```

Then, each time you need to build the application, run the following command:

```sh
docker run --rm -it -v $PWD:/home/user/rustdesk -v rustdesk-git-cache:/home/user/.cargo/git -v rustdesk-registry-cache:/home/user/.cargo/registry -e PUID="$(id -u)" -e PGID="$(id -g)" rustdesk-builder
```

Note that the first build may take longer before dependencies are cached, subsequent builds will be faster. Additionally, if you need to specify different arguments to the build command, you may do so at the end of the command in the `<OPTIONAL-ARGS>` position. For instance, if you wanted to build an optimized release version, you would run the command above followed by `--release`. The resulting executable will be available in the target folder on your system, and can be run with:

```sh
target/debug/rustdesk
```

Or, if you're running a release executable:

```sh
target/release/rustdesk
```

Please ensure that you run these commands from the root of the RustDesk repository, or the application may not find the required resources. Also note that other cargo subcommands such as `install` or `run` are not currently supported via this method as they would install or run the program inside the container instead of the host.

## File Structure

- **[libs/hbb_common](https://github.com/rustdesk/hbb_common)**: config, tcp/udp wrapper, and some other utility functions shared with the server
- **[libs/base](https://github.com/rustdesk/rustdesk/tree/master/libs/base)**: protobuf, fs functions for file transfer, keyboard and platform code used only by this app
- **[libs/scrap](https://github.com/rustdesk/rustdesk/tree/master/libs/scrap)**: screen capture and video codecs
- **[libs/enigo](https://github.com/rustdesk/rustdesk/tree/master/libs/enigo)**: platform specific keyboard/mouse control
- **[libs/clipboard](https://github.com/rustdesk/rustdesk/tree/master/libs/clipboard)**: file copy and paste implementation for Windows, Linux, macOS.
- **[src/ui](https://github.com/rustdesk/rustdesk/tree/master/src/ui)**: obsolete Sciter UI (deprecated)
- **[src/server](https://github.com/rustdesk/rustdesk/tree/master/src/server)**: audio/clipboard/input/video services, and network connections
- **[src/client.rs](https://github.com/rustdesk/rustdesk/tree/master/src/client.rs)**: start a peer connection
- **[src/rendezvous_mediator.rs](https://github.com/rustdesk/rustdesk/tree/master/src/rendezvous_mediator.rs)**: Communicate with [rustdesk-server](https://github.com/rustdesk/rustdesk-server), wait for remote direct (TCP hole punching) or relayed connection
- **[src/platform](https://github.com/rustdesk/rustdesk/tree/master/src/platform)**: platform specific code
- **[flutter](https://github.com/rustdesk/rustdesk/tree/master/flutter)**: Flutter code for desktop and mobile

## Screenshots

![Connection Manager](https://github.com/rustdesk/rustdesk/assets/28412477/db82d4e7-c4bc-4823-8e6f-6af7eadf7651)

![Connected to a Windows PC](https://github.com/rustdesk/rustdesk/assets/28412477/9baa91e9-3362-4d06-aa1a-7518edcbd7ea)

![File Transfer](https://github.com/rustdesk/rustdesk/assets/28412477/39511ad3-aa9a-4f8c-8947-1cce286a46ad)

![TCP Tunneling](https://github.com/rustdesk/rustdesk/assets/28412477/78e8708f-e87e-4570-8373-1360033ea6c5)

## 质量监控面板说明

远程会话中，在工具栏的显示菜单里勾选「显示质量监测」，画面左上角会出现这个面板。上面是这次会话的实时数据，下面一排彩色圆点是各条连接通道的状态。

示例（收起状态）：

```
WebRTC · 建连 264 毫秒 · 每 10 秒更新        ⌄
          Speed  662.96kB/s
            FPS  25
          Delay  9ms
 Target Bitrate  61016kb
          Codec  H264
         Chroma  4:2:0
● 信令W ● 信令T ● 信令U ● 中继T ● 中继W
● API ● WebRTC ● KCP ● 打洞 ● 直连
```

### 标题行

`WebRTC · 建连 264 毫秒 · 每 10 秒更新`

- **第一项**：这次会话实际在用的传输方式，例如 WebRTC、TCP、UDP、Relay（中继）。
- **建连**：从开始连接到连上一共用了多久。
- **每 10 秒更新**：下面那排通道圆点多久重新检测一次。上面的数值指标大约每秒更新一次。
- **右上角的 ⌄**：展开或收起每条通道的详情。

### 数值指标

| 项目 | 含义 | 怎么看 |
|---|---|---|
| Speed | 主控端每秒从被控端收到的全部数据，以视频为主，也包括音频、光标等。单位 kB/s（1 kB = 1024 字节） | 乘以 8 再除以 1000 约等于 Mbps。662.96 kB/s 约等于 5.4 Mbps |
| FPS | 主控端每秒实际解码并画到屏幕上的帧数 | 画面不动时会很低，这是正常的。画面在动、帧数却一直很低，才说明卡 |
| Delay | 被控端测到的两端之间的网络往返时间，单位毫秒 | 只是网络本身，不含编码、解码和显示的时间。这里的颜色固定是绿色，不代表好坏。FPS 为 0 时显示 0 |
| Target Bitrate | 被控端编码器当前的目标码率，单位是 kbps（界面上写作 kb） | 这是编码器「最多可以用」的码率，由画质档位、分辨率和网络状况决定，网络变差时会自动往下调。画面变化少时，实际用量（Speed）会远低于它 |
| Codec | 视频编码格式：H264、H265、VP8、VP9、AV1 | 被控端有硬件编码时多半是 H264 或 H265 |
| Chroma | 色度采样 | 4:2:0 是常规模式，颜色细节减半以节省带宽；4:4:4 是全彩，文字边缘更清楚，但更耗带宽 |
| Transport | 只在 WebRTC 会话里出现，表示 WebRTC 底下实际走的传输 | — |

### 通道圆点

颜色：

| 颜色 | 状态 | 意思 |
|---|---|---|
| 绿 | 使用中 | 这次会话正在走这条通道 |
| 蓝 | 可连通 | 检测能连通，但这次没用它，或者被别的通道抢先了 |
| 红 | 不可达 | 试过，没连上。展开可以看到原因 |
| 灰 | 未尝试 / 已禁用 | 这次没用到，或者被选项、代理设置关掉了 |
| 黄 | 检测中 | 还在检测，结果还没出来 |

通道：

| 简称 | 全称 | 作用 |
|---|---|---|
| 信令W | 信令 WSS | 经 WebSocket（wss）连 ID 服务器：登记本机、查找对方、交换连接信息 |
| 信令T | 信令 TCP | 经 TCP 连 ID 服务器，作用同上 |
| 信令U | 信令 UDP | 经 UDP 连 ID 服务器，也用来检测本机的 NAT 类型 |
| 中继T | 中继 TCP | 经 TCP 连中继服务器。两端打不通时，画面由中继服务器转发 |
| 中继W | 中继 WSS | 经 WebSocket 连中继服务器，作用同上 |
| API | API | 账号登录、通讯录等 HTTP 接口 |
| WebRTC | WebRTC | WebRTC 通道，可能是两端直连，也可能经过中继。展开可以看到 ICE 状态以及是直连还是中继 |
| KCP | KCP | 跑在 UDP 上的可靠传输，UDP 打洞成功后用它来传数据 |
| 打洞 | UDP 打洞 | 两端直接打通 UDP，包括对称型 NAT 的端口预测打洞 |
| 直连 | 直连 TCP | 两端直接建立 TCP 连接，例如在同一局域网里 |

### 示例怎么读

- 这次会话走的是 WebRTC（绿），264 毫秒连上；信令走的是 TCP（信令T 绿）。
- 信令 WSS、信令 UDP、中继 TCP、中继 WSS、API 都能连通（蓝），但这次没用上。
- 打洞是红色：这次 UDP 打洞没成功，展开能看到原因。KCP 和直连是灰色：这次没用到。
- 每秒约 5.4 Mbps、25 帧、网络往返 9 毫秒，用 H264、4:2:0。目标码率约 61 Mbps，实际只用了 5.4 Mbps，说明网络没有限制它，码率高低取决于画面变化多少。

### 展开后的详情

点右上角的 ⌄ 展开，每条通道一行，依次是：

- 名称、入口标签（内网入口或公网入口）、连到的地址和端口；
- 状态、一个毫秒数、多少秒前检测的。毫秒数的含义因行而异：信令、中继、API 这几行是本机到**服务器**的往返时间（或连上服务器用的时间）；WebRTC、KCP、打洞、直连这几行，用上的那条是这次会话**建立连接一共用了多久**（与标题行的「建连」相同），失败的那条是试到失败用了多久；
- 原因说明，例如「未使用（其他通道先连上）」「对称型 NAT，未使用 UDP」「已被选项关闭」「已设置代理，因此禁用」「超时」；
- WebRTC 那一行另外显示 ICE 状态，以及是直连还是中继；
- 信令那几行可能显示 STUN 检测结果，以及同时发起几次 TCP 握手、最快的一次用了多久。

展开后能看到服务器地址，截图发给别人之前，记得把地址遮住。

### 常见疑问

**「信令 TCP」只有 1 ms，WebRTC 却是 264 ms，为什么用的还是 WebRTC？**

这两个数不能放在一起比：

- 信令 TCP 的 1 ms，是本机到 **ID 服务器**的往返时间。信令只负责找到对方、交换连接信息，画面不走这条线。
- WebRTC 的 264 ms，是这次会话从开始连接到连上**一共用的时间**，包括经服务器交换信息、ICE 检测、加密握手。它不是延迟。
- 画面真正的延迟要看上面的 **Delay**（两端之间的往返时间）。WebRTC 那一行如果写着「ICE 使用中 · 直连」，说明画面是两台电脑直接传的，没有经过中继服务器。

至于为什么不是「直连 TCP」：它是灰色的「本次会话未使用」，说明这次根本没有发起 TCP 直连。多条通道是同时尝试的，谁先连上用谁；这一次能用的直连方式就是 WebRTC。两种直连都是两台电脑直接通信，延迟差别不大，所以不影响使用。
