"""Puts the built programs into the two packages of a release.

    pack.py VERSION BUILT OUTPUT

VERSION is the tag, such as v0.2. BUILT holds the programs of both systems.
SHA256SUMS.txt is signed before publishing, the updater refuses it otherwise.
"""
import hashlib, json, os, re, shutil, subprocess, sys, tarfile, zipfile

version, built, output = sys.argv[1], *map(os.path.abspath, sys.argv[2:4])
here = os.path.dirname(os.path.abspath(__file__))
root = os.path.dirname(os.path.dirname(here))


def cargo(*args):
    return subprocess.run(["cargo", *args, "--locked"], cwd=root, check=True, capture_output=True, encoding="utf8").stdout


def third_party():
    """Every crate inside the programs with the license files it brings."""
    packages = {(p["name"], p["version"]): p for p in json.loads(cargo("metadata", "--format-version", "1"))["packages"]}
    used = set()
    for target in ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"):
        for program in ("kurouter-server", "kurouter-desktop"):
            # The vocabulary of a build dependency ends up in the program, see crates/core/build.rs.
            for line in cargo("tree", "-p", program, "-e", "normal", "--prefix", "none", "-f", "{p}", "--target", target).splitlines():
                name, number = (line.split() + ["", ""])[:2]
                if name and not name.startswith("kurouter"):
                    used.add((name, number.removeprefix("v")))
    used |= {key for key in packages if key[0] == "tiktoken-rs"}
    rows, texts = [], {}
    for name, number in sorted(used):
        package = packages[name, number]
        rows.append(f"{name} {number}  {package['license'] or package['license_file']}  {package['repository'] or ''}")
        folder = os.path.dirname(package["manifest_path"])
        for file in sorted(os.listdir(folder)):
            if re.match(r"(?i)(licen[cs]e|copying|notice|copyright|unlicense)", file) and os.path.isfile(f"{folder}/{file}"):
                text = open(f"{folder}/{file}", encoding="utf8", errors="replace").read().strip()
                texts.setdefault(" ".join(text.split()), (text, []))[1].append(f"{name} {number} ({file})")
    out = "Third-party Rust packages used by Kurouter\n\n" + "\n".join(rows) + "\n"
    for text, users in texts.values():
        out += "\n" + "=" * 78 + "\n" + "\n".join(users) + "\n" + "-" * 78 + "\n" + text + "\n"
    return out


def package(system, programs, line_end, encoding):
    name = f"Kurouter-{version}-{system}-x64"
    folder = f"{output}/{name}"
    os.makedirs(f"{folder}/licenses")
    for source, target in programs:
        shutil.copy(f"{built}/{source}", f"{folder}/{target}")
        os.chmod(f"{folder}/{target}", 0o755)
    readme = open(f"{here}/README-{system}.txt", encoding="utf8").read().replace("@VERSION@", version)
    with open(f"{folder}/README.txt", "w", encoding=encoding, newline=line_end) as file:
        file.write(readme)
    shutil.copy(f"{root}/README.md", folder)
    shutil.copytree(f"{root}/docs", f"{folder}/docs", ignore=shutil.ignore_patterns("local"))
    for source in ("LICENSE", "assets/BRANDS.md", "assets/FONT-LICENSE.txt"):
        shutil.copy(f"{root}/{source}", f"{folder}/licenses")
    with open(f"{folder}/licenses/THIRD-PARTY.txt", "w", encoding="utf8", newline="\n") as file:
        file.write(licenses)
    return name


def anonymous(entry):
    entry.uid = entry.gid = 0
    entry.uname = entry.gname = ""
    return entry


number = re.search(r'(?m)^version = "([\d.]+)"', open(f"{root}/Cargo.toml", encoding="utf8").read())[1]
if version != "v" + number.removesuffix(".0"):
    sys.exit(f"{version} does not match the version in Cargo.toml, {number}")
licenses = third_party()
os.makedirs(output)
linux = package("linux", [(n, n) for n in ("kurouter", "kurouter-desktop", "kurouter-adapter")], "\n", "utf8")
windows = package("windows", [(n, n) for n in ("kurouter.exe", "kurouter-desktop.exe", "kurouter-adapter.exe")] + [("kurouter", "kurouter-linux")], "\r\n", "utf-8-sig")
files = [f"{linux}.tar.gz", f"{windows}.zip"]
with tarfile.open(f"{output}/{files[0]}", "w:gz", compresslevel=9) as archive:
    archive.add(f"{output}/{linux}", arcname=linux, filter=anonymous)
with zipfile.ZipFile(f"{output}/{files[1]}", "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
    for folder, _, names in sorted(os.walk(f"{output}/{windows}")):
        for name in sorted(names):
            archive.write(f"{folder}/{name}", os.path.relpath(f"{folder}/{name}", output))
with open(f"{output}/SHA256SUMS.txt", "w", newline="\n") as sums:
    for file in files:
        sums.write(f"{hashlib.sha256(open(f'{output}/{file}', 'rb').read()).hexdigest()}  {file}\n")
for folder in (linux, windows):
    shutil.rmtree(f"{output}/{folder}")
