# UAV Planner 数据内核

本项目使用离线生成的 DEM、DSM 进行航线规划和 Cesium 调试。Rust 服务和 CLI 位于 `packages/planner/`，地图生成器位于 `packages/map-generator/`，Cesium 调试端位于 `packages-private/web/`。生成数据和构建产物位于 Git 忽略的 `target/`。

## 本机构建

从仓库根目录执行以下命令。`packages/planner` 的 Cargo 包名是 `uav-planner`。请先安装 Rust 和目标平台的本地链接工具。仓库自带的 GDAL 绑定对应 **GDAL 3.13.x**，编译和运行都需要同平台、同架构的 GDAL 库。[Rust 安装](https://rust-lang.org/install) · [GDAL 安装](https://gdal.org/en/stable/download.html)

### macOS

安装 Xcode Command Line Tools（`xcode-select --install`），并准备与本机架构匹配的 Conda 环境。已有 GDAL 3.13.x 的 `gis` 环境可以直接激活。首次创建时执行：

```sh
conda create -n gis -c conda-forge --strict-channel-priority "libgdal-core=3.13.*" pkg-config
```

Apple Silicon 使用 `aarch64-apple-darwin`。Intel Mac 使用 `x86_64-apple-darwin`，并将下方命令中的目标替换为该值。

```sh
conda activate gis
export PKG_CONFIG_PATH="$CONDA_PREFIX/lib/pkgconfig"
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-rpath,$CONDA_PREFIX/lib"
pkg-config --modversion gdal

rustup target add aarch64-apple-darwin
cargo build --locked --release -p uav-planner --bin uav-planner \
  --target aarch64-apple-darwin
./target/aarch64-apple-darwin/release/uav-planner --help
```

### Linux

在目标架构的 Linux 环境中构建。先安装本地 C 编译工具，例如 Debian 或 Ubuntu 上的 `sudo apt-get install build-essential`。如果发行版已经提供 GDAL 3.13.x，可使用系统 GDAL 开发包和 `pkg-config`。下面以 Conda Forge 提供的 GDAL 3.13.x 为例。已有同版本的 `gis` 环境时可跳过创建步骤。

```sh
conda create -n gis -c conda-forge --strict-channel-priority "libgdal-core=3.13.*" pkg-config
conda activate gis
export PKG_CONFIG_PATH="$CONDA_PREFIX/lib/pkgconfig"
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-rpath,$CONDA_PREFIX/lib"
pkg-config --modversion gdal

rustup target add x86_64-unknown-linux-gnu
cargo build --locked --release -p uav-planner --bin uav-planner \
  --target x86_64-unknown-linux-gnu
./target/x86_64-unknown-linux-gnu/release/uav-planner --help
ldd ./target/x86_64-unknown-linux-gnu/release/uav-planner
```

Linux ARM64 使用 `aarch64-unknown-linux-gnu`。运行时需要能找到 GDAL 动态库及其依赖。若在 macOS 上指定 Linux 目标，需额外配置 Linux 交叉链接器、目标 sysroot 和指向该 sysroot 的 `pkg-config`。上面的 Linux 命令适用于在 Linux 上直接构建。[pkg-config 交叉编译配置](https://docs.rs/pkg-config/latest/pkg_config/#cross-compilation)

### Windows

**在 Windows 上可通过 WSL 2 构建和运行。** 在管理员 PowerShell 安装 Ubuntu：

```powershell
wsl --install -d Ubuntu
```

按提示重启后打开 Ubuntu，在 WSL 内安装 Rust 和 Linux 版 Conda，再进入项目根目录执行上面的 [Linux 构建](#linux)。产物是 Linux 可执行文件，在 WSL 内运行。[Microsoft WSL 安装指南](https://learn.microsoft.com/windows/wsl/install)

**原生 Windows `.exe` 目前尚未支持。** [地图文件版本检查](packages/planner/src/lib.rs) 使用 `std::os::unix::fs::MetadataExt`，须先实现 Windows 文件标识读取。适配后，Windows x64 可使用 `x86_64-pc-windows-msvc` 目标，所需依赖包括 Visual Studio C++ Build Tools、Windows SDK 和包含 `gdal_i.lib` 的 GDAL 3.13.x x64 开发包。[Windows Rust 环境配置](https://learn.microsoft.com/windows/dev-environment/rust/setup) · [项目 GDAL 链接脚本](vendor/gdal/gdal-sys/build.rs)

### 构建其他工作区目标

在 macOS、Linux 或 WSL 配好相应环境后，可以生成调试地图和运行工作区测试：

```sh
cargo build --locked -p map-generator
cargo test --workspace --locked
```

## 离线生成调试地图

```sh
cargo run --locked -p map-generator -- --output target/demo-map --seed 20261204 --dsm-size 512
cargo run --locked -p uav-planner -- serve \
  --dem target/demo-map/dem.tif --dsm target/demo-map/dsm.tif
```

`map-generator` 只写出 `dem.tif` 和 `dsm.tif`。两张栅格采样同一套米制裸地高程场，地形包含山脊、河谷和多尺度起伏。同一 `--seed` 可复现栅格高程。DEM 覆盖 WGS 84 bbox `[117.418876, 34.393448, 119.20135, 36.213317]`。`--dsm-size` 指定以默认选点附近为中心的正方形 DSM 边长，单位为米。上例生成 512 × 512 米、0.5 米分辨率的 DSM，包含屋顶、树冠和缺测区域。地图仅用于开发和测试。

本项目的调试流程使用生成器产出的两张 TIFF。启动时显式传入地图路径。如果输出目录已存在，先移走旧目录，或通过 `--output` 指定新目录。

## 查询调试地图

```sh
target/debug/uav-planner endpoints --dem target/demo-map/dem.tif \
  --start-lon 118.5 --start-lat 35.5 --end-lon 118.1 --end-lat 35.1
target/debug/uav-planner window --dem target/demo-map/dem.tif \
  --lon 118.5 --lat 35.5 --width 3 --height 2
```

起终点成功返回 JSON。覆盖外返回非零退出码和 `ENDPOINT_OUTSIDE_DEM`，并在采样两端之前完成判定。范围内无高程返回 `ENDPOINT_DEM_NODATA`。窗口从包含指定坐标的像元向东、向南展开，返回按行排列的 JSON 数组，未知像元为 `null`。源文件读取失败返回 `DEM_READ_ERROR`。

测试会在临时目录创建合成栅格。

## 离线固定高度规划

`datum` 必须匹配已确认的 DSM 垂直 CRS。可选的 `exclusion_rectangles` 使用 EPSG:32650 米制 `[西, 南, 东, 北]` 矩形。生成地图使用米制 WGS 84 椭球高。示例高度仅用于离线检查。在项目根目录运行：

```sh
cat > target/mission.json <<'EOF'
{
  "datum": "EPSG:4979",
  "altitude_m": 100,
  "clearance_m": 10,
  "horizontal_margin_m": 1,
  "search_padding_m": 30,
  "exclusion_rectangles": []
}
EOF

target/debug/uav-planner plan --mission target/mission.json \
  --dem target/demo-map/dem.tif --dsm target/demo-map/dsm.tif \
  --start-lon 118.25007835663733 --start-lat 35.17222870987046 \
  --end-lon 118.25018814807284 --end-lat 35.17222757663472
```

成功结果中的 `waypoints_utm` 按 EPSG:32650 米制折线解释，`altitude_m` 按任务基准解释。

Web 接口语义见 [ARCHITECTURE.md](ARCHITECTURE.md)，字段与调用示例见运行中的 [Swagger 在线文档](http://127.0.0.1:8080/docs/)。

默认绑定回环地址。内网联调时通过 `--bind` 指定监听地址。

## 在 CesiumJS 中调试 API

前端位于 `packages-private/web/`，使用 Vite、Vue、TypeScript 和 CesiumJS（Node.js 22.12 或更新版本）。先启动 Rust 服务，再从项目根目录运行：

```sh
npm --prefix packages-private/web ci
npm --prefix packages-private/web run dev
```

打开 Vite 显示的地址（默认 [127.0.0.1:5173](http://127.0.0.1:5173/)）。Vite 会把 API、服务状态和 Swagger 请求代理到 `http://127.0.0.1:8080`。如果后端运行在其他地址，可以通过 `UAV_API_ORIGIN=http://127.0.0.1:8081 npm --prefix packages-private/web run dev` 指定。运行 `npm --prefix packages-private/web run typecheck` 单独检查类型。

构建发布版时运行：

```sh
npm --prefix packages-private/web run build
npm --prefix packages-private/web run preview
```

静态文件输出到 `packages-private/web/dist/`。用 Vite 预览时打开 [127.0.0.1:4173](http://127.0.0.1:4173/)，同样由 Vite 代理到 Rust。独立部署前端时，由静态站点托管 `packages-private/web/dist/`，并在该站点的网关转发 `/v1/`、`/healthz`、`/readyz` 和 `/docs/`；Vite 的代理仅用于开发和预览。Cesium 资源随构建部署，无需浏览器加载外部 CDN 或提供 ion 令牌。页面叠加 DEM 和 DSM 瓦片轮廓，支持「定位 DSM」、地图选点、表单提交及查看状态码和耗时，成功时按 `data.waypoints` 绘制航线，并标出首航点和悬停接管点。地面起终点标记贴合当前背景地形，空中航点保留接口返回的椭球高。覆盖轮廓不代表轮廓内所有像元都有效。默认使用椭球底面；点击「ion 地形」并输入可读取 Cesium World Terrain 的令牌即可加载真实地形背景。令牌只在当前页面使用，不保存。ion 地形不参与后端规划校验。

提交规划后，页面自动订阅任务的 SSE 结果。刷新同一标签页可重新订阅上一次任务。独立部署时，网关需允许 `/v1/routes/jobs/{id}/events` 持续传输并关闭响应缓冲。

默认使用严格模式。调试缺测区域时，可在表单切换到「兼容模式」，或在请求加 `"mode": "compatible"`。服务先尝试严格规划，仅在地图数据不足时放宽缺测像元的检查；已知障碍、已知超限、DEM 端点越界和搜索预算仍生效。若目标缺测且未指定悬停高度，使用已有 DSM 数据计算；目标周围没有有效 DSM 时使用巡航高度。成功响应在 `meta.planning_mode` 标明实际使用 `strict` 或 `compatible`。受理前的业务错误使用 `application/problem+json`。受理后的失败由 `failed` 事件推送，可用任务编号和 `X-Request-Id` 追踪。

## 生成地图格式

- DEM 使用北向上的 EPSG:4326 单波段地面高程。DSM 使用北向上的 EPSG:32650、0.5 米 Float32 单波段表面高程。高程单位为米，垂直参考为 WGS 84 椭球高。
- DSM 的 NoData 表示缺测。规划按任务窗口从 DEM 采样地面高程，用于比较最大离地真高。高程精度取决于原始 DEM。
