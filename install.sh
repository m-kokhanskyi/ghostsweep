#!/bin/sh
# Installs the latest ghostsweep release for macOS or Linux, without Rust and
# without root, and starts it: every 15 minutes it cleans up what dead sessions
# left. An update keeps the config, also a mode turned off with `disable`.
#   GHOSTSWEEP_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
#   GHOSTSWEEP_VERSION      a tag such as v0.1.0 (default: the latest release)
#   GHOSTSWEEP_NO_TIMER=1   only put the binary there; `ghostsweep install` starts it
set -eu

fail() {
	echo "ghostsweep: $*" >&2
	exit 1
}

main() {
	repo=https://github.com/m-kokhanskyi/ghostsweep
	dir=${GHOSTSWEEP_INSTALL_DIR:-$HOME/.local/bin}
	if [ -n "${GHOSTSWEEP_VERSION:-}" ]; then
		from=$repo/releases/download/$GHOSTSWEEP_VERSION
	else
		from=$repo/releases/latest/download
	fi
	from=${GHOSTSWEEP_DOWNLOAD_URL:-$from} # for tests

	arch=$(uname -m)
	case $(uname -s) in
	Darwin)
		# A shell under Rosetta calls an Apple silicon Mac x86_64.
		[ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] && arch=arm64
		system=apple-darwin
		;;
	Linux) system=unknown-linux-musl ;;
	*) fail "no release for $(uname -s). On Windows use install.ps1" ;;
	esac
	case $arch in
	arm64 | aarch64) arch=aarch64 ;;
	x86_64 | amd64) arch=x86_64 ;;
	*) fail "no release for $arch. Try: cargo install --git $repo" ;;
	esac
	archive=ghostsweep-$arch-$system.tar.gz

	command -v curl >/dev/null || fail "curl is needed"
	tmp=$(mktemp -d)
	trap 'rm -rf "${tmp:?}"' EXIT
	echo "Downloading $archive"
	curl -fsSL --retry 3 -o "$tmp/$archive" "$from/$archive" || fail "could not download $from/$archive"
	curl -fsSL --retry 3 -o "$tmp/SHA256SUMS" "$from/SHA256SUMS" || fail "could not download the checksums"

	want=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
	if command -v sha256sum >/dev/null; then
		got=$(sha256sum "$tmp/$archive")
	else
		got=$(shasum -a 256 "$tmp/$archive")
	fi
	[ -n "$want" ] && [ "${got%% *}" = "$want" ] || fail "the checksum of $archive is wrong; nothing was installed"

	tar -xzf "$tmp/$archive" -C "$tmp"
	mkdir -p "$dir"
	# Beside the old one first: a rename never leaves half a file.
	cp "$tmp/ghostsweep/ghostsweep" "$dir/.ghostsweep.new"
	chmod 755 "$dir/.ghostsweep.new"
	if ! version=$("$dir/.ghostsweep.new" --version); then
		rm -f "$dir/.ghostsweep.new"
		fail "the downloaded program does not start on this computer; nothing was installed"
	fi
	mv -f "$dir/.ghostsweep.new" "$dir/ghostsweep"

	echo "Installed $version in $dir"
	case :$PATH: in
	*":$dir:"*) ;;
	*) echo "Add it to your PATH: export PATH=\"$dir:\$PATH\"" ;;
	esac
	[ -z "${GHOSTSWEEP_NO_TIMER:-}" ] || return 0
	# This script is the input of the shell; the questions need the terminal.
	input=/dev/null
	if (: </dev/tty) 2>/dev/null; then input=/dev/tty; fi
	"$dir/ghostsweep" install <"$input" || fail "the program is installed, but it could not be started. Try again: $dir/ghostsweep install"
	echo "'ghostsweep status' shows what the next pass cleans, 'ghostsweep uninstall' stops it."
}

main
