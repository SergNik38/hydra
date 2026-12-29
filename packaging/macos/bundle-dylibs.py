#!/usr/bin/env python3
"""Bundle non-system dylibs into a macOS .app and verify the result.

Hydra's release app links FFmpeg and dav1d (and anything those libraries in
turn depend on).  Those libraries are installed into a private media prefix;
this helper copies the ones an app needs into Contents/Frameworks, rewrites
install names and dependency references to @rpath/<basename>, and checks that
every non-system dependency of every Mach-O in the app resolves to a file in
the app.

Usage:
    bundle-dylibs.py --app DIR --lib-dir DIR [--lib-dir DIR ...]
    bundle-dylibs.py --app DIR --check

Bundle mode needs at least one --lib-dir.  The first library directory is
normally the media prefix's lib directory ($MEDIA_PREFIX/lib); package.sh
passes it explicitly.  Additional directories can be given for a development
build (for example a Homebrew FFmpeg), and are searched in order.  Every
FFmpeg/dav1d shared library in those directories is bundled, plus every
non-system dependency they (or the app itself) reference.

Check mode only reads the app.  It exits non-zero when a non-system
dependency cannot be resolved inside the bundle, when an @rpath can resolve
somewhere outside the bundle, when the main executable or a bundled dylib
has a non-system LC_RPATH pointing outside the bundle, or when a Mach-O in the
app does not contain every architecture of the main executable.
"""

from __future__ import annotations

import argparse
import filecmp
import os
import shutil
import subprocess
import sys
import tempfile

MAIN_EXECUTABLE = "Contents/MacOS/hydra"
FRAMEWORKS_RPATH = "@executable_path/../Frameworks"
LOADER_RPATH = "@loader_path"

# Libraries the media prefix installs.  Every versioned (and unversioned
# symlink) file with one of these names in a --lib-dir is bundled, even if
# nothing in the current app links it.
SEED_LIBRARY_STEMS = (
    "libavcodec",
    "libavdevice",
    "libavfilter",
    "libavformat",
    "libavutil",
    "libdav1d",
    "libswresample",
    "libswscale",
)

# dyld system locations that must never be bundled; dependency references
# under these prefixes are left untouched.
SYSTEM_PREFIXES = ("/usr/lib", "/System", "/Library/Apple")

MACHO_MAGICS = frozenset(
    {
        b"\xfe\xed\xfa\xce",  # MH_MAGIC
        b"\xce\xfa\xed\xfe",  # MH_CIGAM
        b"\xfe\xed\xfa\xcf",  # MH_MAGIC_64
        b"\xcf\xfa\xed\xfe",  # MH_CIGAM_64
        b"\xca\xfe\xba\xbe",  # FAT_MAGIC
        b"\xbe\xba\xfe\xca",  # FAT_CIGAM
        b"\xca\xfe\xba\xbf",  # FAT_MAGIC_64
        b"\xbf\xba\xfe\xca",  # FAT_CIGAM_64
    }
)


class BundleError(Exception):
    """A problem that should be reported without a Python traceback."""


def run(args):
    """Run a macOS tool and turn a failure into a helpful BundleError."""
    try:
        result = subprocess.run(
            args, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE
        )
    except OSError as exc:
        raise BundleError(f"could not run {args[0]}: {exc}") from exc
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip()
        shown = " ".join(args)
        raise BundleError(
            f"{shown} failed (exit {result.returncode}): {detail or '<no output>'}"
        )
    return result.stdout


def is_system_path(path):
    return any(path == prefix or path.startswith(prefix + "/") for prefix in SYSTEM_PREFIXES)


def is_macho(path):
    try:
        with open(path, "rb") as handle:
            return handle.read(4) in MACHO_MAGICS
    except OSError:
        return False


def macho_archs(path):
    """Return the architecture names lipo reports for a Mach-O file."""
    archs = run(["lipo", "-archs", path]).split()
    if not archs:
        raise BundleError(f"lipo -archs returned no architectures for {path}")
    return archs


def missing_archs(required, available):
    """Architectures required by the app that a file does not contain."""
    return [arch for arch in required if arch not in available]


def path_within(path, root):
    """True when the resolved path is root or lives below it."""
    try:
        resolved = os.path.realpath(path)
        root = os.path.realpath(root)
        return os.path.commonpath([resolved, root]) == root
    except (OSError, ValueError):
        return False


def macho_ids(path):
    """Return the install names (LC_ID_DYLIB) of a Mach-O, if any."""
    lines = [line.strip() for line in run(["otool", "-D", path]).splitlines()]
    return {line for line in lines if line and not line.endswith(":")}


def otool_dependencies(path):
    """Return the libraries listed by otool -L, without compatibility info."""
    dependencies = []
    for line in run(["otool", "-L", path]).splitlines():
        if not line.startswith("\t"):
            continue
        entry = line.strip().split(" (compatibility version", 1)[0]
        if entry and entry not in dependencies:
            dependencies.append(entry)
    return dependencies


def macho_dependencies(path):
    """Dependencies of a Mach-O, excluding its own install name."""
    ids = macho_ids(path)
    return [entry for entry in otool_dependencies(path) if entry not in ids]


def rpaths(path):
    """Return the LC_RPATH values of a Mach-O, in load-command order."""
    values = []
    in_rpath = False
    for line in run(["otool", "-l", path]).splitlines():
        command = line.strip()
        if command == "cmd LC_RPATH":
            in_rpath = True
        elif in_rpath and command.startswith("path "):
            value = command[len("path ") :]
            suffix = value.rfind(" (offset ")
            if suffix != -1:
                value = value[:suffix]
            if value and value not in values:
                values.append(value)
            in_rpath = False
        elif command.startswith("cmd "):
            in_rpath = False
    return values


def dependency_basename(ref):
    """The file name a dependency reference asks for."""
    if ref.startswith("@rpath/"):
        name = ref[len("@rpath/") :]
        if not name or "/" in name or name in (".", ".."):
            raise BundleError(
                f"unsupported @rpath dependency {ref!r}: expected @rpath/<name>"
            )
        return name
    if ref.startswith("@loader_path/") or ref.startswith("@executable_path/"):
        name = ref.rsplit("/", 1)[1]
    elif ref.startswith("@"):
        raise BundleError(f"unsupported dependency form {ref!r}")
    else:
        name = ref.rsplit("/", 1)[-1]
    if not name or name in (".", ".."):
        raise BundleError(f"invalid dependency path {ref!r}")
    return name


def seed_library_name(name):
    if not name.endswith(".dylib"):
        return False
    stem = name[: -len(".dylib")]
    return any(stem == base or stem.startswith(base + ".") for base in SEED_LIBRARY_STEMS)


class App:
    """The layout rules for a Hydra.app bundle."""

    def __init__(self, path, main_executable):
        if os.path.isabs(main_executable):
            raise BundleError("--main-executable must be relative to --app")
        relative = os.path.normpath(main_executable)
        if relative == os.pardir or relative.startswith(os.pardir + os.sep):
            raise BundleError(f"--main-executable escapes --app: {main_executable}")

        self.root = os.path.realpath(path)
        if not os.path.isdir(self.root):
            raise BundleError(f"app bundle does not exist: {path}")
        if not os.path.isdir(os.path.join(self.root, "Contents")):
            raise BundleError(f"not an app bundle (no Contents directory): {path}")

        self.main = os.path.realpath(os.path.join(self.root, relative))
        if not path_within(self.main, self.root):
            raise BundleError(f"main executable escapes the app bundle: {self.main}")
        if not os.path.isfile(self.main):
            raise BundleError(f"missing main executable: {self.main}")
        if not is_macho(self.main):
            raise BundleError(f"main executable is not a Mach-O file: {self.main}")
        self.main_archs = macho_archs(self.main)

        self.executable_dir = os.path.dirname(self.main)
        self.frameworks = os.path.join(self.root, "Contents", "Frameworks")

    def contains(self, path):
        return path_within(path, self.root)

    def ensure_frameworks_dir(self):
        if os.path.lexists(self.frameworks):
            if os.path.islink(self.frameworks) or not os.path.isdir(self.frameworks):
                raise BundleError(
                    f"refusing unexpected Frameworks path: {self.frameworks}"
                )
        else:
            os.makedirs(self.frameworks, mode=0o755)
        if not self.contains(self.frameworks):
            raise BundleError(
                f"Contents/Frameworks resolves outside the app: {self.frameworks}"
            )
        return self.frameworks

    def expand_rpath(self, value, referrer):
        """Expand @executable_path/@loader_path in an LC_RPATH value."""
        if value == "@executable_path":
            return self.executable_dir
        if value.startswith("@executable_path/"):
            return os.path.normpath(
                os.path.join(self.executable_dir, value[len("@executable_path/") :])
            )
        if value == "@loader_path":
            return os.path.dirname(referrer)
        if value.startswith("@loader_path/"):
            return os.path.normpath(
                os.path.join(os.path.dirname(referrer), value[len("@loader_path/") :])
            )
        if value.startswith("@"):
            return None
        if value.startswith("/"):
            return os.path.normpath(value)
        return None

    def expand_dependency(self, ref, referrer):
        """Expand @executable_path/@loader_path in a dependency reference."""
        if ref == "@executable_path":
            return self.executable_dir
        if ref.startswith("@executable_path/"):
            return os.path.normpath(
                os.path.join(self.executable_dir, ref[len("@executable_path/") :])
            )
        if ref == "@loader_path":
            return os.path.dirname(referrer)
        if ref.startswith("@loader_path/"):
            return os.path.normpath(
                os.path.join(os.path.dirname(referrer), ref[len("@loader_path/") :])
            )
        if ref.startswith("/"):
            return os.path.normpath(ref)
        return None

    def rpath_candidates(self, ref, referrer):
        """Files an @rpath dependency could resolve to (referrer then main)."""
        name = ref[len("@rpath/") :]
        values = rpaths(referrer)
        if os.path.realpath(referrer) != self.main:
            values += [value for value in rpaths(self.main) if value not in values]
        seen = set()
        for value in values:
            expanded = self.expand_rpath(value, referrer)
            if expanded is None:
                continue
            candidate = os.path.normpath(os.path.join(expanded, name))
            if candidate not in seen:
                seen.add(candidate)
                yield candidate


class Planner:
    """Collect the library graph and the dependency rewrites it needs."""

    def __init__(self, app, lib_dirs):
        self.app = app
        self.lib_dirs = lib_dirs
        # canonical basename -> real source file
        self.sources = {}
        # referrer path -> [(old dependency, @rpath/<canonical>), ...]
        self.changes = {}
        self.queue = []
        self.scanned = set()

    def plan(self):
        for lib_dir in self.lib_dirs:
            try:
                entries = sorted(os.scandir(lib_dir), key=lambda entry: entry.name)
            except OSError as exc:
                raise BundleError(f"cannot read --lib-dir {lib_dir}: {exc}") from exc
            for entry in entries:
                if not seed_library_name(entry.name):
                    continue
                if not entry.is_file(follow_symlinks=True):
                    continue
                self.add_source(entry.path, f"library in {lib_dir}")
        self.queue.append(self.app.main)
        while self.queue:
            path = self.queue.pop(0)
            if path in self.scanned:
                continue
            self.scanned.add(path)
            if path == self.app.main:
                self.scan_app_references(path)
            else:
                self.scan_source_references(path)
        return self

    def add_source(self, path, origin):
        real = os.path.realpath(path)
        if not os.path.isfile(real):
            raise BundleError(f"library is not a regular file: {path}")
        if not is_macho(real):
            raise BundleError(f"library is not a Mach-O file: {real}")
        archs = macho_archs(real)
        missing = missing_archs(self.app.main_archs, archs)
        if missing:
            raise BundleError(
                f"{origin} does not contain the main executable's architecture(s) "
                f"{', '.join(missing)}: {real} (has {', '.join(archs)}; main "
                f"executable {self.app.main} is {', '.join(self.app.main_archs)})"
            )
        if self.app.contains(real):
            raise BundleError(
                f"refusing to bundle a file from the app itself ({origin}): {real}"
            )
        name = os.path.basename(real)
        if not name or name in (".", "..") or "/" in name:
            raise BundleError(f"refusing unsafe library name {name!r} from {real}")
        if not macho_ids(real):
            raise BundleError(f"library has no LC_ID_DYLIB install name: {real}")

        existing = self.sources.get(name)
        if existing is not None:
            if existing != real:
                raise BundleError(
                    f"duplicate bundled library name {name!r}: both {existing} and {real}"
                )
            return name
        self.sources[name] = real
        self.queue.append(real)
        return name

    def scan_app_references(self, path):
        for ref in macho_dependencies(path):
            if is_system_path(ref):
                continue
            if self.app_owned(ref, path):
                continue
            self.plan_external(ref, path)

    def scan_source_references(self, path):
        for ref in macho_dependencies(path):
            if is_system_path(ref):
                continue
            self.plan_external(ref, path)

    def app_owned(self, ref, referrer):
        """True when ref already resolves to a file inside the bundle."""
        if ref.startswith("@rpath/"):
            dependency_basename(ref)  # reject nested/traversal forms early
            inside = False
            for candidate in self.app.rpath_candidates(ref, referrer):
                if not os.path.isfile(candidate):
                    continue
                if not self.app.contains(os.path.realpath(candidate)):
                    # A run path outside the bundle wins over (or competes
                    # with) the bundled copy.  Rewrite the reference and
                    # remove the external run path below instead of trusting it.
                    return False
                inside = True
            return inside
        if ref.startswith("@loader_path/") or ref.startswith("@executable_path/"):
            resolved = self.app.expand_dependency(ref, referrer)
            if resolved is None:
                return False
            if not self.app.contains(resolved):
                raise BundleError(
                    f"dependency {ref!r} of {referrer} escapes the app bundle"
                )
            if not os.path.isfile(resolved):
                return False
            if not self.app.contains(os.path.realpath(resolved)):
                raise BundleError(
                    f"dependency {ref!r} of {referrer} is a symlink outside the app bundle"
                )
            return True
        if ref.startswith("@"):
            raise BundleError(
                f"unsupported dependency form {ref!r} in {referrer}"
            )
        if ref.startswith("/"):
            if os.path.isfile(ref) and self.app.contains(os.path.realpath(ref)):
                return True
            return False
        # A bare relative name is not resolved against the bundle by dyld.
        return False

    def plan_external(self, ref, referrer):
        name = dependency_basename(ref)
        candidates = []
        for lib_dir in self.lib_dirs:
            candidate = os.path.join(lib_dir, name)
            if os.path.isfile(candidate):
                real = os.path.realpath(candidate)
                if real not in candidates:
                    candidates.append(real)
        if not candidates:
            searched = ", ".join(self.lib_dirs)
            raise BundleError(
                f"cannot bundle dependency {ref!r} of {referrer}: no {name!r} "
                f"in any --lib-dir ({searched}).  If this is the Hydra media "
                "prefix, build it first with: bash tools/package/build-media-deps-macos.sh"
            )
        if len(candidates) > 1:
            raise BundleError(
                f"duplicate dependency path for {ref!r} of {referrer}: "
                f"{name!r} resolves to different files: {', '.join(sorted(candidates))}"
            )
        canonical = self.add_source(candidates[0], f"dependency {ref!r} of {referrer}")
        replacement = f"@rpath/{canonical}"
        if replacement != ref:
            changes = self.changes.setdefault(referrer, [])
            pair = (ref, replacement)
            if pair not in changes:
                changes.append(pair)


def copy_source(app, canonical, source):
    """Copy source into Frameworks, returning whether it must be rewritten."""
    frameworks = app.ensure_frameworks_dir()
    destination = os.path.join(frameworks, canonical)
    if not app.contains(destination):
        raise BundleError(f"refusing to write outside the app: {destination}")
    if os.path.islink(destination) or (
        os.path.lexists(destination) and not os.path.isfile(destination)
    ):
        raise BundleError(f"refusing non-file destination: {destination}")

    if os.path.isfile(destination):
        if filecmp.cmp(source, destination, shallow=False):
            os.chmod(destination, 0o755)
            return True
        # A previous run's rewritten copy.  Only accept it when its install
        # name shows that it is the bundled form of this library; otherwise a
        # different file would be silently replaced under the same name.
        if f"@rpath/{canonical}" in macho_ids(destination):
            return False
        raise BundleError(
            f"duplicate path {destination}: existing file differs from {source} "
            f"and is not a bundled copy (install name @rpath/{canonical})"
        )

    handle, temporary = tempfile.mkstemp(prefix=".bundle-dylibs-", dir=frameworks)
    try:
        with os.fdopen(handle, "wb") as output, open(source, "rb") as input_file:
            shutil.copyfileobj(input_file, output, length=1024 * 1024)
        os.chmod(temporary, 0o755)
        os.replace(temporary, destination)
    except BaseException:
        try:
            os.unlink(temporary)
        except OSError:
            pass
        raise
    return True


def external_rpaths(app, path):
    """LC_RPATH values on path that point outside the app and system dirs."""
    external = []
    for value in rpaths(path):
        expanded = app.expand_rpath(value, path)
        if expanded is None:
            continue
        if is_system_path(expanded) or app.contains(expanded):
            continue
        external.append(value)
    return external


def install_name_tool(path, *, new_id=None, changes=(), remove_rpaths=(), add_rpaths=()):
    args = ["install_name_tool"]
    if new_id is not None:
        args += ["-id", new_id]
    for old, new in changes:
        if old != new:
            args += ["-change", old, new]
    for value in remove_rpaths:
        args += ["-delete_rpath", value]
    for value in add_rpaths:
        args += ["-add_rpath", value]
    if len(args) == 1:
        return
    args.append(path)
    run(args)


def rewrite_main(app, planner):
    path = app.main
    changes = planner.changes.get(path, [])
    remove = external_rpaths(app, path)
    add = [] if FRAMEWORKS_RPATH in rpaths(path) else [FRAMEWORKS_RPATH]
    if changes or remove or add:
        install_name_tool(
            path, changes=changes, remove_rpaths=remove, add_rpaths=add
        )


def rewrite_library(app, planner, canonical, source, rewrite):
    if not rewrite:
        # This framework is already in its bundled form; leave it alone.
        return
    destination = os.path.join(app.frameworks, canonical)
    changes = planner.changes.get(source, [])
    remove = external_rpaths(app, destination)
    add = [] if LOADER_RPATH in rpaths(destination) else [LOADER_RPATH]
    install_name_tool(
        destination,
        new_id=f"@rpath/{canonical}",
        changes=changes,
        remove_rpaths=remove,
        add_rpaths=add,
    )


def find_machos(app):
    """Yield every regular-file Mach-O in the app, rejecting escaping symlinks."""
    machos = []
    for directory, dirnames, filenames in os.walk(app.root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        for name in dirnames:
            path = os.path.join(directory, name)
            if os.path.islink(path) and not app.contains(path):
                raise BundleError(
                    f"symlink escapes the app bundle: {path} -> {os.path.realpath(path)}"
                )
        for name in filenames:
            path = os.path.join(directory, name)
            if os.path.islink(path):
                if not app.contains(path):
                    raise BundleError(
                        f"symlink escapes the app bundle: {path} -> {os.path.realpath(path)}"
                    )
                continue
            if is_macho(path):
                machos.append(path)
    return machos


def verify_installed_dependency(app, referrer, ref):
    if ref.startswith("@rpath/"):
        dependency_basename(ref)
        existing = [
            candidate
            for candidate in app.rpath_candidates(ref, referrer)
            if os.path.isfile(candidate)
        ]
        outside = [
            candidate
            for candidate in existing
            if not app.contains(os.path.realpath(candidate))
        ]
        if outside:
            raise BundleError(
                f"{referrer} depends on {ref!r}, which can resolve outside the app "
                f"bundle ({outside[0]})"
            )
        if not existing:
            values = ", ".join(rpaths(referrer) + rpaths(app.main)) or "<none>"
            raise BundleError(
                f"{referrer} depends on {ref!r}, which does not resolve inside the "
                f"app bundle (rpaths: {values})"
            )
        return

    if ref.startswith("@loader_path/") or ref.startswith("@executable_path/"):
        resolved = app.expand_dependency(ref, referrer)
        if resolved is None:
            raise BundleError(f"unsupported dependency {ref!r} in {referrer}")
        if not app.contains(os.path.realpath(resolved)):
            raise BundleError(
                f"{referrer} depends on {ref!r}, which resolves outside the app bundle "
                f"({resolved})"
            )
        if not os.path.isfile(resolved):
            raise BundleError(
                f"{referrer} depends on {ref!r}, which does not exist in the app bundle "
                f"({resolved})"
            )
        return

    if ref.startswith("@"):
        raise BundleError(
            f"unsupported non-system dependency form {ref!r} in {referrer}"
        )
    if ref.startswith("/"):
        if not os.path.isfile(ref):
            raise BundleError(
                f"{referrer} depends on non-system library {ref!r}, which is not "
                "bundled and does not exist"
            )
        if not app.contains(os.path.realpath(ref)):
            raise BundleError(
                f"{referrer} depends on non-system library {ref!r} outside the app bundle"
            )
        return
    raise BundleError(
        f"{referrer} has non-system dependency {ref!r} that is not an absolute "
        "or @rpath path"
    )


def verify_managed_rpaths(app, path):
    for value in rpaths(path):
        expanded = app.expand_rpath(value, path)
        if expanded is None:
            continue
        if is_system_path(expanded) or app.contains(expanded):
            continue
        raise BundleError(
            f"{path} has non-system LC_RPATH {value!r} pointing outside the app "
            f"bundle ({expanded}); dyld could load a library outside the app"
        )


def verify_app(app):
    machos = find_machos(app)
    if app.main not in machos:
        raise BundleError(f"main executable was not found as a Mach-O: {app.main}")
    for path in machos:
        archs = macho_archs(path)
        missing = missing_archs(app.main_archs, archs)
        if missing:
            raise BundleError(
                f"{path} does not contain the main executable's architecture(s) "
                f"{', '.join(missing)} (has {', '.join(archs)}; main executable "
                f"{app.main} is {', '.join(app.main_archs)})"
            )
    for path in machos:
        for ref in macho_dependencies(path):
            if is_system_path(ref):
                continue
            verify_installed_dependency(app, path, ref)

    # The main executable and dylibs we place in Frameworks must not keep a
    # run path that could load code outside the bundle.  (Other nested tools,
    # such as the torrent bridge, are not rewritten by this helper.)
    managed = [app.main]
    managed += [path for path in machos if path_within(path, app.frameworks)]
    for path in managed:
        verify_managed_rpaths(app, path)
    return machos


def normalize_lib_dirs(raw_dirs, app):
    lib_dirs = []
    for raw in raw_dirs:
        path = os.path.abspath(raw)
        if not os.path.isdir(path):
            raise BundleError(f"--lib-dir does not exist or is not a directory: {raw}")
        real = os.path.realpath(path)
        if app.contains(real):
            raise BundleError(
                f"--lib-dir must not be inside the app bundle: {raw} ({real})"
            )
        if real not in lib_dirs:
            lib_dirs.append(real)
    return lib_dirs


def bundle(app, lib_dirs):
    planner = Planner(app, lib_dirs).plan()
    app.ensure_frameworks_dir()
    rewrites = {}
    for canonical in sorted(planner.sources):
        rewrites[canonical] = copy_source(
            app, canonical, planner.sources[canonical]
        )
    rewrite_main(app, planner)
    for canonical in sorted(planner.sources):
        rewrite_library(
            app,
            planner,
            canonical,
            planner.sources[canonical],
            rewrites[canonical],
        )
    verify_app(app)


def check(app):
    verify_app(app)


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description=(
            "Bundle non-system dylibs into a macOS app's Contents/Frameworks "
            "or verify that every non-system dependency resolves inside it."
        )
    )
    parser.add_argument("--app", required=True, metavar="DIR", help="path to Hydra.app")
    parser.add_argument(
        "--main-executable",
        default=MAIN_EXECUTABLE,
        metavar="REL",
        help=f"main executable relative to the app (default: {MAIN_EXECUTABLE})",
    )
    parser.add_argument(
        "--lib-dir",
        action="append",
        default=[],
        metavar="DIR",
        help=(
            "directory containing FFmpeg/dav1d libraries; repeatable and "
            "searched in order (required unless --check)"
        ),
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="only verify an existing app; never copy or rewrite files",
    )
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(argv)
    try:
        app = App(args.app, args.main_executable)
        if args.check:
            if args.lib_dir:
                raise BundleError("--lib-dir cannot be used with --check")
            check(app)
            print(f"verified self-contained Mach-O dependencies in {app.root}")
        else:
            if not args.lib_dir:
                raise BundleError("bundle mode needs at least one --lib-dir")
            lib_dirs = normalize_lib_dirs(args.lib_dir, app)
            bundle(app, lib_dirs)
            print(f"bundled dependencies into {app.root}")
    except BundleError as exc:
        print(f"bundle-dylibs.py: error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
