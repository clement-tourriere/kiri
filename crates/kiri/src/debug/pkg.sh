#!/bin/bash
# pkg: more tools in a `kiri debug` session. mise first, Alpine's packages for
# what mise can't run on musl. What mise must never read (the target's
# mise.toml, .tool-versions and the like) is settled by the image's environment
# and /etc/kiri/mise.toml (toolbox.rs).
tools=/kiri-tools
# "command package" lines from Alpine's index, made with the toolbox.
table=/etc/kiri/commands
usage='pkg install NAME[@VERSION]...   mise'\''s tools, else Alpine'\''s packages (psql, redis-cli, nvim...)
pkg remove NAME...
pkg list
pkg help'

say() { echo "pkg: $*" >&2; }

# Nothing here, mise and apk included, looks at the folder pkg is run from.
cd / || exit 1
case ${1-} in
  help | -h | --help) echo "$usage"; exit ;;
esac

# One install or removal at a time, across the sessions that share the volume.
# What runs meanwhile doesn't get the lock (`9>&-`): a process it leaves behind,
# as busybox's timeout does, would keep it.
locked() {
  exec 9>$tools/lock
  flock -n 9 || { say "waiting for another session's install"; flock 9; }
}

# A name as typed: what mise calls it (nothing: Alpine only), Alpine's package,
# and the command that shows it runs.
names() {
  mise=$1 apk=$1 cmd=$1 several=
  case $1 in
    rg | ripgrep) mise=ripgrep apk=ripgrep cmd=rg ;;
    python | python3 | pip) mise=python apk=python3 cmd=python3 ;;
    node | nodejs | npm) mise=node apk=nodejs cmd=node ;;
    go | golang) mise=go ;;
    btm | bottom) mise=bottom apk=bottom cmd=btm ;;
    nvim | neovim) mise='' apk=neovim cmd=nvim ;;
    psql | postgresql) mise='' apk=postgresql18-client cmd=psql ;;
    java) mise='' apk=openjdk21 cmd=java ;;
    redis | redis-cli) mise='' apk=redis cmd=redis-cli ;;
    sqlite | sqlite3) mise='' apk=sqlite cmd=sqlite3 ;;
    mysql | mariadb) mise='' apk=mariadb-client cmd=mariadb ;;
    aws | awscli | aws-cli) mise='' apk=aws-cli cmd=aws ;;
    *) provides "$1" ;;
  esac
  state=$tools/state/${cmd//\//_}
}

# Alpine's package for a command that nothing of mise's and no package is named
# after (dig: bind-tools): one sets $apk, more are listed in $several.
provides() {
  local found
  [ -r $table ] && ! in_registry "$1" || return 0
  found=$(awk -v c="$1" '$1 == c { print $2 }' $table)
  case $'\n'$found$'\n' in
    $'\n\n' | *$'\n'"$1"$'\n'*) ;;
    *$'\n'*$'\n'*$'\n') several=$(echo $found) ;;
    *) apk=$found ;;
  esac
}

# Whether mise's download for a backend ("core:node", "aqua:x/y") is ready to
# run here. Of mise's own tools only these are: others are compiled (ruby,
# erlang), installed by an installer (rust) or need glibc (java, deno). Nor is
# tokei, which aqua would build, or yarn, which needs a node.
ready() {
  case $1 in
    core:node* | core:python* | core:go | core:go@* | core:bun* | core:zig*) ;;
    core:* | aqua:XAMPPRocky/tokei* | aqua:yarnpkg/*) return 1 ;;
  esac
}

# Whether mise has a tool of that name that is ready to run: its registry
# without plugins, which mise's configuration turns off.
in_registry() {
  local found
  found=$(mise registry -- "$1" 2>/dev/null)
  [ -n "$found" ] && ready "${found%% *}"
}

# Whether it starts at all: one built for another libc or machine doesn't.
runs() {
  timeout 20 "$1" --version </dev/null >/dev/null 2>&1
  case $? in 126 | 127 | 132 | 134 | 135 | 136 | 139) return 1 ;; esac
}

# A program of mise's, on PATH. A script in place of a link: npm and others find
# their files from the path they are run by. Never written through a link.
expose() {
  local at=$tools/bin/${1##*/}
  rm -f "$at" && printf '#!/bin/sh\nexec "%s" "$@"\n' "$1" >"$at" && chmod 755 "$at"
}

# The record of a name: "mise TOOL VERSION" or "apk PACKAGE VERSION", then the
# programs exposed for it.
forget() {
  [ -f "$state" ] || return 0
  { read -r _; while read -r program; do rm -f "$tools/bin/$program"; done; } <"$state"
  rm -f "$state"
}

known_to_mise() {
  [ -n "$mise" ] && { [[ $mise == *:* ]] || in_registry "$mise"; }
}

by_mise() {
  local version=$1 where dir file bins=() main=()
  mise install "$mise@$version" >&2 || return 1
  where=$(mise where "$mise@$version") || return 1
  while read -r dir; do
    for file in "$dir"/*; do [ -f "$file" ] && [ -x "$file" ] && bins+=("$file"); done
  done < <(mise bin-paths "$mise@$version")
  for file in "${bins[@]}"; do [ "${file##*/}" = "$cmd" ] && main+=("$file"); done
  # None carries the name: every one of them has to run.
  [ ${#main[@]} -gt 0 ] || main=("${bins[@]}")
  [ ${#main[@]} -gt 0 ] || { say "$mise installed no program"; mise uninstall "$mise@${where##*/}" >&2; return 1; }
  for file in "${main[@]}"; do
    runs "$file" || { say "mise's $mise ${where##*/} does not run here"; mise uninstall "$mise@${where##*/}" >&2; return 1; }
  done
  forget
  {
    echo "mise $mise ${where##*/}"
    for file in "${bins[@]}"; do expose "$file" && echo "${file##*/}"; done
  } >"$state"
  # A privileged target's session, and a pod's, have no volume to keep it in.
  mountpoint -q $tools && file= || file=", for this session only"
  say "$mise ${where##*/} installed from mise$file"
  # The toolbox's own programs come first on PATH.
  for file in "${main[@]}"; do
    where=$(command -v "${file##*/}") && [ "$where" != "$tools/bin/${file##*/}" ] &&
      say "${file##*/} is still $where: run $tools/bin/${file##*/} for the one just installed"
  done
  return 0
}

by_apk() {
  local version file had=
  apk info -e "$apk" >/dev/null && had=1
  if ! apk add --update-cache --cache-dir $tools/apk "$apk" >&2; then
    # apk still wants one it could not download, and every later install would fail on it.
    [ -n "$had" ] || apk del "$apk" >/dev/null 2>&1
    return 1
  fi
  version=$(apk list --installed "$apk" 2>/dev/null | head -n 1 | cut -d' ' -f1)
  file=$(command -v "$cmd") || file=$(apk info -L "$apk" 2>/dev/null | grep -m 1 -E '^(usr/)?s?bin/' | sed 's|^|/|')
  if [ -n "$file" ] && ! runs "$file"; then
    say "Alpine's $apk does not run here"
    apk del "$apk" >&2
    return 1
  fi
  forget
  echo "apk $apk ${version#"$apk"-}" >"$state"
  say "${version:-$apk} installed from Alpine's packages, for this session only"
}

# NAME[@VERSION].
split() {
  name=$1 version=
  [[ $1 != ?*@* ]] || name=${1%@*} version=${1##*@}
}

install_one() {
  local name version
  split "$1"
  case $name in
    core:* | aqua:* | github:* | gitlab:* | ubi:* | http:*) ready "$name" ;;
    *:*) false ;;
  esac || {
    say "$name: mise would build it, run another installer or lack what it needs: pkg takes what comes ready to run (core:node, python, go, bun, zig; aqua:, github:, gitlab:, ubi:, http:), or a name on its own (pkg install ${name##*[:/]})"
    return 1
  }
  names "$name"
  [ -z "$several" ] || { say "several of Alpine's packages have $name, pkg install one of: $several"; return 1; }
  if known_to_mise; then
    by_mise "${version:-latest}" && return
    [ -z "$version" ] || { say "mise can't give $name@$version here: nothing else was installed"; return 1; }
    say "trying Alpine's package"
  elif [ -n "$version" ]; then
    say "$name@$version: mise has no $name here, and Alpine's packages have one version each (pkg install $name)"
    return 1
  fi
  by_apk && return
  say "neither mise nor Alpine could give $name"
  return 1
}

# For the session's offer (/etc/kiri/bashrc): what `pkg install` would take for
# a command, with neither the network nor a write: "mise TOOL", "apk PACKAGE",
# "several PACKAGE...", or nothing.
if [ "${1-}" = which ]; then
  LC_ALL=C
  [[ $# -eq 2 && $2 =~ ^[A-Za-z0-9_][A-Za-z0-9._+-]{0,63}$ ]] || exit 1
  # A package's name that `install` takes, and no command's.
  case $2 in ripgrep | nodejs | golang | bottom | neovim | postgresql | sqlite | awscli | aws-cli) exit 1 ;; esac
  names "$2"
  if [ -n "$several" ]; then echo "several $several"
  elif known_to_mise; then echo "mise $mise"
  # (Alpine's table has `java` under java-common, which is only the launcher.)
  elif [ "$2" = java ] || grep -q -F -x -e "$2 $apk" $table 2>/dev/null; then echo "apk $apk"
  else exit 1; fi
  exit
fi
mkdir -p $tools/bin $tools/state $tools/apk 2>/dev/null && [ -w $tools ] || { say "can't write $tools: pkg needs a session that is root"; exit 1; }

case ${1-} in
  install | add)
    shift
    [ $# -gt 0 ] || { echo "$usage" >&2; exit 2; }
    locked
    failed=
    for wanted; do
      install_one "$wanted" 9>&- || failed="$failed ${wanted}"
    done
    [ -z "$failed" ] || {
      # Only a session has the volume, and can be asked for again from outside.
      [ -z "${KIRI_DEBUG_TARGET-}" ] || ! mountpoint -q $tools || { timeout 5 getent hosts dl-cdn.alpinelinux.org >/dev/null 9>&-; } 2>/dev/null ||
        say "no network in this target: from outside, run kiri debug$(printf ' --tools %s' $failed) $KIRI_DEBUG_TARGET"
      exit 1
    }
    ;;
  remove | rm)
    shift
    [ $# -gt 0 ] || { echo "$usage" >&2; exit 2; }
    locked
    code=0
    for name; do
      names "$name"
      [ -f "$state" ] || { say "pkg did not install $name"; code=1; continue; }
      read -r source package version <"$state"
      case $source in
        mise) mise uninstall "$package@$version" >&2 9>&- || code=1 ;;
        apk) ! apk info -e "$package" >/dev/null || apk del "$package" >&2 9>&- || code=1 ;;
      esac
      forget
      say "removed $name"
    done
    exit $code
    ;;
  list | ls)
    for state in $tools/state/*; do
      [ -f "$state" ] || continue
      read -r source package version <"$state"
      note=
      [ "$source" != apk ] || apk info -e "$package" >/dev/null || note='(not in this session: pkg install it again)'
      printf '%-14s %-5s %s %s %s\n' "${state##*/}" "$source" "$package" "$version" "$note"
    done
    ;;
  # For --tools, at a session's start: what Alpine gave the throwaway install
  # comes back from the volume's cache, with no network needed.
  restore)
    shift
    locked
    for wanted; do
      split "$wanted"
      names "$name"
      [ -f "$state" ] || continue
      read -r source package _ <"$state"
      [ "$source" = apk ] || continue
      # apk warns of the repositories it can't reach, even told not to: only a failure is worth saying.
      said=$(apk add --no-network --cache-dir $tools/apk "$package" 2>&1 9>&-) || say "could not bring back $package: $said"
    done
    ;;
  *)
    echo "$usage" >&2
    exit 2
    ;;
esac
