# setup.py — PyPI shim: 二进制仅在"安装时"下载(bdist_wheel / install 两个命令钩子)
# 原理: pip 装 sdist → 本地 bdist_wheel → 钩子先下载平台二进制+SHA256 校验 → 注入 wheel scripts → pip 安装到 venv bin
# K坑: 下载绝不能放在模块级/__main__ — 任何 setup 命令(sdist/egg_info)都会执行整个脚本导致误下载
import hashlib, io, os, platform, shutil, sys, tarfile, tempfile, urllib.request, zipfile

import setuptools

REPO = "iamsamyiok/freehand-rs"          # <- 改
BIN_NAME = "freehand-rs"                 # <- 改: Cargo bin name
VERSION = os.environ.get("SHIM_VERSION", "0.6.0")

MAPPING = {
    ("Windows", "AMD64"): ("x86_64-pc-windows-msvc", "zip"),
    ("Windows", "ARM64"): ("aarch64-pc-windows-msvc", "zip"),
    ("Linux", "x86_64"): ("x86_64-unknown-linux-gnu", "tar.xz"),
    ("Linux", "aarch64"): ("aarch64-unknown-linux-gnu", "tar.xz"),
    ("Darwin", "x86_64"): ("x86_64-apple-darwin", "tar.xz"),
    ("Darwin", "arm64"): ("aarch64-apple-darwin", "tar.xz"),
}

def fetch(url):
    req = urllib.request.Request(url, headers={"User-Agent": "pip-shim/1.0"})
    with urllib.request.urlopen(req, timeout=120) as r:
        return r.read()

def download_binary():
    """下载并解出平台二进制 -> 返回暂存路径(供 setuptools scripts 复制)"""
    key = (platform.system(), platform.machine())
    if key not in MAPPING:
        sys.exit(f"[shim] 暂不支持平台 {key} — 请到 https://github.com/{REPO}/releases 手动下载")
    target, ext = MAPPING[key]
    tag = f"v{VERSION}"
    base = f"https://github.com/{REPO}/releases/download/{tag}"
    archive = f"{BIN_NAME}-{target}.{ext}"   # cargo-dist 资产名不含版本号(版本只在 URL 路径)
    url = f"{base}/{archive}"
    print(f"[shim] 下载 {url}")
    data = fetch(url)
    try:  # SHA256 对账(cargo-dist 产物名=sha256.sum; 兼容单文件 .sha256)
        expect = None
        for sumfile in ("sha256.sum", f"{archive}.sha256"):
            try:
                txt = fetch(f"{base}/{sumfile}").decode()
                lines = txt.splitlines() if sumfile == "sha256.sum" else [f"<hash>  {archive}"]
                expect = next((l.split()[0] for l in lines if archive in l), None)
                if expect:
                    break
            except Exception:
                continue
        if not expect:
            raise StopIteration
        actual = hashlib.sha256(data).hexdigest()
        if expect != actual:
            sys.exit(f"[shim] SHA256 不符! expect={expect} actual={actual}")
        print(f"[shim] SHA256 校验通过 {actual[:16]}...")
    except StopIteration:
        print("[shim] SHA256SUMS 无此文件, 跳过校验(请人工核对)")
    staging = os.path.join(tempfile.gettempdir(), f"freehand-shim-{VERSION}")   # 移出 build/: setuptools 会扫描 build/ 下的文件当 py 源码编译
    os.makedirs(staging, exist_ok=True)
    with tempfile.TemporaryDirectory() as td:
        apath = os.path.join(td, archive)
        io.open(apath, "wb").write(data)
        if ext == "zip":
            with zipfile.ZipFile(apath) as z:
                z.extractall(td)
        else:
            with tarfile.open(apath) as t:
                t.extractall(td)
        exe = BIN_NAME + (".exe" if os.name == "nt" else "")
        found = None
        for root, _, files in os.walk(td):
            if exe in files:
                found = os.path.join(root, exe); break
        if not found:
            sys.exit(f"[shim] 压缩包内找不到 {exe}")
        dest = os.path.join(staging, exe)
        shutil.copy2(found, dest)
        if os.name != "nt":
            os.chmod(dest, 0o755)
    return dest

# ---- 安装时钩子: wheel 构建后直接注入 .data/scripts ----
# 设计: 不碰 setuptools 命令(build_scripts/import 路径在新版碎片化), 只挂 bdist_wheel
# 注入 = 往 wheel zip 写 {pkg}.data/scripts/exe + 更新 RECORD; pip 安装时落到 Scripts 目录(PATH)
import base64, glob, hashlib, zipfile

from wheel.bdist_wheel import bdist_wheel as _bdist_wheel

def _inject_into_wheel(whl_path, exe_path):
    pkg = os.path.basename(whl_path).split("-")[0]
    target = f"{pkg}.data/scripts/{os.path.basename(exe_path)}"
    with zipfile.ZipFile(whl_path) as z:
        data = {n: z.read(n) for n in z.namelist()}
    record = next(n for n in data if n.endswith(".dist-info/RECORD"))  # dist-info 名带版本, 自动发现
    rec = data.pop(record, b"").decode("utf-8", "replace")
    blob = io.open(exe_path, "rb").read()
    data[target] = blob
    digest = base64.urlsafe_b64encode(hashlib.sha256(blob).digest()).rstrip(b"=").decode()
    rec += f"{target},sha256={digest},{len(blob)}\n"
    data[record] = rec.encode("utf-8")
    with zipfile.ZipFile(whl_path, "w", zipfile.ZIP_DEFLATED) as z:
        for n, b in data.items():
            z.writestr(n, b)

class BDistWheel(_bdist_wheel):
    def run(self):
        exe = download_binary()
        super().run()
        dist_dir = getattr(self, "dist_dir", None) or "."
        whls = glob.glob(os.path.join(dist_dir, "*.whl"))
        if whls:
            _inject_into_wheel(max(whls, key=os.path.getmtime), exe)
            print(f"[shim] 已注入 {os.path.basename(exe)} → wheel .data/scripts")
        else:
            print("[shim] ⚠ 未找到构建产物 wheel")

setuptools.setup(
    name="freehand-rs",
    version=VERSION,
    description="Minimal Rust coding agent harness (prebuilt binaries fetched from GitHub Releases at install)",
    long_description=io.open("README.md", encoding="utf-8").read() if os.path.exists("README.md") else "",
    long_description_content_type="text/markdown",
    python_requires=">=3.8",
    license="MIT",
    url=f"https://github.com/{REPO}",
    packages=[],
    cmdclass={"bdist_wheel": BDistWheel},
    classifiers=[
        "Environment :: Console",
        "Intended Audience :: Developers",
        "Programming Language :: Rust",
        "Topic :: Software Development",
    ],
)