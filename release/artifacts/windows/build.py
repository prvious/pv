"""Build Windows x64 resource candidates locally, without publishing a release."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile

HERE = Path(__file__).resolve().parent
RECIPES = HERE.parent / "recipes"
PINS = json.loads((HERE / "sources.json").read_bytes())


def source(cache, name, pin=None):
    path = cache / name
    if pin is None:
        pin = PINS[name]
    if not path.exists():
        subprocess.run(["curl.exe", "-fsSL", "--retry", "3", "-o", path, pin["url"]], check=True)
    with path.open("rb") as file:
        if hashlib.file_digest(file, "sha256").hexdigest() != pin["sha256"]:
            raise ValueError(f"Checksum mismatch for {path}")
    return path


def archive(root, output, resource, track):
    # One root per archive, including the same legal files as native Unix builds.
    recipe = "php" if resource == "frankenphp" else resource
    for legal in ["LICENSE", "NOTICE"]:
        if not (root / legal).exists():
            shutil.copyfile(RECIPES / recipe / legal, root / legal)
    platform = "any" if resource == "composer" else "windows-amd64"
    name = f"{resource}-{track}-{platform}"
    destination = output / f"{name}.tar.gz"
    with tarfile.open(destination, "w:gz", compresslevel=1) as writer:
        writer.add(root, arcname=name)
    print(destination, flush=True)


def sql(cache, work, engine, track, version):
    with zipfile.ZipFile(source(cache, f"{engine}-{track}.zip")) as package:
        if engine == "mysql":
            root = work / f"mysql-{version}-winx64"
            for file in package.namelist():
                if not file.endswith((".pdb", "-debug.exe", "-debug.dll")):
                    package.extract(file, work)
            with zipfile.ZipFile(source(cache, "mysql-zones.zip")) as zones:
                (script,) = [name for name in zones.namelist() if name.endswith("/timezone_posix.sql")]
                (root / "share/timezone_posix.sql").write_bytes(zones.read(script))
            return root

        root = work / "pgsql"
        for file in package.namelist():
            if file.startswith(("pgsql/bin/", "pgsql/lib/", "pgsql/include/", "pgsql/share/")) or (
                file.count("/") == 1 and file.endswith(".txt")
            ):
                package.extract(file, work)
    with tarfile.open(source(cache, "pgvector.tar.gz")) as vector:
        vector.extractall(work, filter="data")
    (directory,) = work.glob("pgvector-*")
    subprocess.run(["nmake.exe", "/NOLOGO", "/F", "Makefile.win", "install"],
                   cwd=directory, env={**os.environ, "PGROOT": str(root)}, check=True)
    shutil.copyfile(directory / "LICENSE", root / "PGVECTOR-LICENSE")
    return root


def single(cache, work, resource):
    root = work / resource
    (root / "bin").mkdir(parents=True)
    with zipfile.ZipFile(source(cache, f"{resource}.zip")) as package:
        package.extract(f"{resource}.exe", root / "bin")
        if "LICENSE" in package.namelist():
            package.extract("LICENSE", root)
    return root


def patch(path, old, new):
    data = path.read_bytes()
    if data.count(old) != 1:
        raise ValueError(f"Recheck Windows compatibility patch for {path}")
    path.write_bytes(data.replace(old, new))


def native_libraries(cache, src):
    baseline = json.loads((src / "vcpkg.json").read_bytes())["builtin-baseline"]
    if baseline not in PINS["vcpkg.zip"]["url"]:
        raise ValueError("Update the vcpkg snapshot for this FrankenPHP release")
    directory = cache / f"vcpkg-{baseline}"
    if not directory.exists():
        with zipfile.ZipFile(source(cache, "vcpkg.zip")) as package:
            package.extractall(cache)
    if not (directory / "vcpkg.exe").exists():
        subprocess.run([directory / "bootstrap-vcpkg.bat", "-disableMetrics"], cwd=directory, check=True)
    # The verified source snapshot already contains the pinned baseline.
    subprocess.run([directory / "vcpkg.exe", "install", "brotli:x64-windows",
                    "pthreads:x64-windows", "--classic", "--disable-metrics"], cwd=directory, check=True)
    return directory / "installed/x64-windows"


def php(cache, work, output, track, version, server):
    root = work / "php"
    binary = root / "bin"
    for name, location in [(f"php-{track}.zip", binary), (f"devel-{track}.zip", work / "sdk")]:
        if version not in PINS[name]["url"]:
            raise ValueError(f"Update PHP Windows pins for {version}")
        with zipfile.ZipFile(source(cache, name)) as package:
            package.extractall(location)
    (sdk,) = (work / "sdk").iterdir()
    if PINS["frankenphp.tar.gz"]["sha256"] != server["source_sha256"]:
        raise ValueError("Update the FrankenPHP source pin")
    for name in ["frankenphp.tar.gz", "watcher.tar"]:
        with tarfile.open(source(cache, name)) as package:
            package.extractall(work, filter="data")
    src = work / ("frankenphp-" + server["version"])
    watcher = work / "x86_64-pc-windows-msvc"

    # Unlike 8.6, each supported php8embed.lib defines its own TLS cache.
    patch(src / "frankenphp.c", b"TSRMLS_MAIN_CACHE_DEFINE()",
          b"#if PHP_VERSION_ID >= 80600\nTSRMLS_MAIN_CACHE_DEFINE()\n#endif")
    include = sdk / "include"
    if track == "8.3":
        # The 8.3 SDK disables __vectorcall for Clang, but its import
        # library exports vectorcall symbols. Match the 8.4 headers.
        patch(include / "Zend/zend_portability.h",
              b"_MSC_VER >= 1800 && !defined(__clang__)", b"_MSC_VER >= 1800")
        header = include / "Zend/zend_call_stack.h"
        header.write_bytes(b"#include <intrin.h>\n" + header.read_bytes())

    libraries = native_libraries(cache, src)
    includes = [libraries / "include", watcher, include,
                *(include / name for name in ["main", "TSRM", "Zend", "ext"])]
    libpaths = [libraries / "lib", watcher, binary, sdk / "lib"]
    environment = dict(os.environ, CC="clang", CXX="clang++", CGO_ENABLED="1",
                       PKG_CONFIG_PATH=str(libraries / "lib/pkgconfig"), GOTOOLCHAIN="local",
                       CGO_CFLAGS="-DFRANKENPHP_VERSION=" + server["version"] + " " +
                       " ".join(f'"-I{path.as_posix()}"' for path in includes),
                       CGO_LDFLAGS=" ".join(f'"-L{path.as_posix()}"' for path in libpaths)
                       + " -lbrotlienc -llibwatcher-c -lphp8ts -lphp8embed")
    if not shutil.which("pkg-config"):
        tools = libraries.parents[1] / "downloads/tools/msys2"
        environment["PKG_CONFIG"] = str(next(tools.glob("*/mingw64/bin/pkg-config.exe")))
    custom = f"FrankenPHP {server['version']} PHP {version} Caddy"
    caddy = "github.com/caddyserver/caddy/v2"
    flags = (f"-extldflags=-fuse-ld=lld -X '{caddy}.CustomVersion={custom}' "
             f"-X '{caddy}.CustomBinaryName=frankenphp' "
             f"-X '{caddy}/modules/caddyhttp.ServerHeader=FrankenPHP Caddy'")
    worker = work / "frankenphp"
    executable = worker / "bin/frankenphp.exe"
    executable.parent.mkdir(parents=True)
    subprocess.run(["go", "build", "-mod=readonly", "-tags=nobadger,nomysql,nopgx,deprecated_topic,deprecated_claim",
                    "-ldflags=" + flags, "-o", executable], cwd=src / "caddy/frankenphp",
                   env=environment, check=True)
    for dll in binary.glob("*.dll"):
        shutil.copy2(dll, executable.parent)
    shutil.copytree(binary / "ext", executable.parent / "ext")
    shutil.copy2(watcher / "libwatcher-c.dll", executable.parent)
    for name in ["brotlienc", "brotlidec", "brotlicommon", "pthreadVC3"]:
        shutil.copy2(libraries / "bin" / (name + ".dll"), executable.parent)
    for name in ["pthreads", "brotli"]:
        shutil.copyfile(libraries / "share" / name / "copyright", worker / (name + "-LICENSE"))
    shutil.copyfile(src / "LICENSE", worker / "FRANKENPHP-LICENSE")
    shutil.copyfile(binary / "license.txt", worker / "PHP-LICENSE")
    for directory in [binary, executable.parent]:
        shutil.copyfile(source(cache, "ca-dated.pem"), directory / "cacert.pem")
    actual = subprocess.check_output([binary / "php.exe", "-n", "-r", "echo PHP_VERSION;"], text=True)
    if actual != version or not subprocess.check_output([executable, "version"], text=True).startswith(custom):
        raise ValueError("The PHP CLI and worker versions must match")
    archive(root, output, "php", track)
    archive(worker, output, "frankenphp", track)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("resource", choices=["caddy", "composer", "mysql", "postgres", "mailpit", "rustfs", "php"])
    parser.add_argument("track")
    parser.add_argument("--cache", type=Path, default=Path("target/windows-upstream"))
    parser.add_argument("--output", type=Path, default=Path("target/windows-artifacts"))
    args = parser.parse_args()
    resource, track = args.resource, args.track
    recipes = {"php": "tracks.toml", "composer": "composer.toml"}
    recipe = RECIPES / resource / recipes.get(resource, "recipe.toml")
    manifest = tomllib.loads(recipe.read_text(encoding="utf8"))
    tracks = {item["name"]: item for item in manifest["tracks"]}
    if track not in tracks:
        parser.error(f"Unknown {resource} track {track}")
    cache, output = args.cache.resolve(), args.output.resolve()
    cache.mkdir(parents=True, exist_ok=True)
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as directory:
        work = Path(directory)
        if resource == "php":
            php(cache, work, output, track, tracks[track]["php_version"], manifest["frankenphp"])
            return
        version = tracks[track]["upstream_version"]
        if resource == "composer":
            # Reuse the portable PHAR and its existing recipe pins.
            pin = tracks[track]
            phar = source(cache, "composer.phar", {"sha256": pin["source_sha256"], "url": pin["source_url"]})
            root = work / "composer"
            root.mkdir()
            shutil.copyfile(phar, root / "composer.phar")
            archive(root, output, resource, track)
            return
        database = resource in ("mysql", "postgres")
        pin = f"{resource}-{track}.zip" if database else f"{resource}.zip"
        if version not in PINS[pin]["url"]:
            raise ValueError(f"Update Windows pins for {resource} {version}")
        if database:
            root = sql(cache, work, resource, track, version)
        else:
            root = single(cache, work, resource)
        archive(root, output, resource, track)


if __name__ == "__main__":
    main()
