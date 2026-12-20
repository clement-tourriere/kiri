#!/bin/bash
# pkg: more tools in a `kiri debug` session. mise first, Alpine's packages for
# what mise can't run on musl. What mise must never read (the target's
# mise.toml, .tool-versions and the like) is settled by the image's environment
# and /etc/kiri/mise.toml (toolbox.rs).
tools=/kiri-tools
# Alpine's packages last a session, and so does the record of them: here, in the
# session's own container.
ours=/var/lib/kiri-pkg
# "command package" lines from Alpine's index, made with the toolbox.
table=/etc/kiri/commands
usage='pkg install NAME[@VERSION]...   mise'\''s tools, else Alpine'\''s packages (psql, redis-cli, nvim...)
pkg remove NAME...
pkg list
pkg help'

# mise's tools that have nothing to run on this machine, "TOOL why", made with
# the toolbox.
unready=/etc/kiri/mise-unready

# At a terminal, marks and colours, and one line while something installs, its
# output kept for a failure. Anywhere else, plain lines and all of it.
tty='' good=pkg: bad=pkg: note=pkg: dim='' off=''
if [ -t 2 ] && [ "${TERM-}" != dumb ]; then
  tty=1 good=✓ bad=✗ note=·
  [ -n "${NO_COLOR-}" ] || good=$'\e[32m✓\e[0m' bad=$'\e[31m✗\e[0m' note=$'\e[38;5;244m·\e[0m' dim=$'\e[38;5;244m' off=$'\e[0m'
fi
say() { echo "$note $*" >&2; }
fail() { echo "$bad $*" >&2; }

# quiet WHAT CMD...: at a terminal a line says WHAT meanwhile, and what CMD
# prints is kept for `shown`. A job of a script ignores Ctrl-C: it is ended here.
log=
trap '[ -z "$log" ] || rm -f "$log"' EXIT
quiet() {
  local what=$1 code i=0 marks='⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏'
  shift
  [ -n "$tty" ] && { [ -n "$log" ] || log=$(mktemp); } || { "$@" >&2; return; }
  "$@" >"$log" 2>&1 &
  trap 'kill $! 2>/dev/null; printf "\r\e[K" >&2; exit 130' INT TERM HUP
  while kill -0 $! 2>/dev/null; do
    printf '\r\e[K%s %s%s%s' "${marks:i++%10:1}" "$dim" "$what" "$off" >&2
    sleep 0.1
  done
  wait $!
  code=$?
  trap - INT TERM HUP
  printf '\r\e[K' >&2
  return $code
}
# The end of what the last one said, after it failed.
shown() {
  [ -z "$log" ] || tr '\r' '\n' <"$log" | sed 's/\x1b\[[0-9;?]*[A-Za-z]//g' | tr -d '\000-\010\013-\037' | grep -v '^[[:space:]]*$' |
    tail -n 15 | sed "s/^/  $dim/; s/\$/$off/" >&2
}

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
  mine=$ours/${cmd//\//_}
}

# Alpine's package for a command that nothing of mise's and no package is named
# after (dig: bind-tools): one sets $apk, more are listed in $several.
provides() {
  local found
  [ -r $table ] || return 0
  ! in_registry "$1" || unfit >/dev/null || return 0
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

# Why mise can't give its $mise on this machine, if the table says so.
unfit() {
  awk -v tool="$mise" '$1 == tool { sub(/^[^ ]+ /, ""); print; found = 1; exit } END { exit !found }' $unready 2>/dev/null
}

# A download of $mise did not run here, with this mise: noted in the volume, and
# not offered again. Typed by hand, `pkg install` tries once more.
mise_and_tool() { echo "$(mise --version 2>/dev/null | cut -d' ' -f1) $mise"; }
spent() { [ -f $tools/did-not-run ] && grep -q -F -x -e "$(mise_and_tool)" $tools/did-not-run; }

known_to_mise() {
  [ -n "$mise" ] || return 1
  [[ $mise == *:* ]] || { in_registry "$mise" && ! unfit >/dev/null; } || return 1
  [ -z "${KIRI_PKG_OFFERED-}" ] || ! spent
}

# Why mise's was not had. Not at a terminal it is said at once; at one, only if
# Alpine can't give the tool either.
gave_up() {
  why=$1
  [ -n "$tty" ] || say "$1"
}

by_mise() {
  local version=$1 where dir file bins=() main=()
  quiet "installing $mise from mise" mise install "$mise@$version" || return 1
  where=$(mise where "$mise@$version") || return 1
  while read -r dir; do
    for file in "$dir"/*; do [ -f "$file" ] && [ -x "$file" ] && bins+=("$file"); done
  done < <(mise bin-paths "$mise@$version")
  for file in "${bins[@]}"; do [ "${file##*/}" = "$cmd" ] && main+=("$file"); done
  # None carries the name: every one of them has to run.
  [ ${#main[@]} -gt 0 ] || main=("${bins[@]}")
  [ ${#main[@]} -gt 0 ] || { gave_up "$mise installed no program"; quiet "removing $mise" mise uninstall "$mise@${where##*/}"; return 1; }
  for file in "${main[@]}"; do
    runs "$file" && continue
    gave_up "mise's $mise ${where##*/} does not run here"
    spent || mise_and_tool >>$tools/did-not-run
    # Quietly: what is worth telling is that it doesn't run.
    mise uninstall "$mise@${where##*/}" >/dev/null 2>&1 9>&-
    return 1
  done
  forget
  {
    echo "mise $mise ${where##*/}"
    for file in "${bins[@]}"; do expose "$file" && echo "${file##*/}"; done
  } >"$state"
  # A privileged target's session, and a pod's, have no volume to keep it in.
  mountpoint -q $tools && file= || file=", for this session only"
  if [ -n "$tty" ]; then
    echo "$good $mise ${where##*/} ${dim}from mise${file:-, kept for later sessions}$off" >&2
  else
    say "$mise ${where##*/} installed from mise$file"
  fi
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
  if ! quiet "installing $apk from Alpine's packages" apk add --update-cache --cache-dir $tools/apk "$apk"; then
    # apk still wants one it could not download, and every later install would fail on it.
    [ -n "$had" ] || apk del "$apk" >/dev/null 2>&1
    return 1
  fi
  version=$(apk list --installed "$apk" 2>/dev/null | head -n 1 | cut -d' ' -f1)
  file=$(command -v "$cmd") || file=$(apk info -L "$apk" 2>/dev/null | grep -m 1 -E '^(usr/)?s?bin/' | sed 's|^|/|')
  if [ -n "$file" ] && ! runs "$file"; then
    log=
    fail "Alpine's $apk does not run here"
    quiet "removing $apk" apk del "$apk"
    return 1
  fi
  record_apk "$version"
  if [ -n "$tty" ]; then
    echo "$good ${version:-$apk} ${dim}from Alpine's packages, for this session only$off" >&2
  else
    say "${version:-$apk} installed from Alpine's packages, for this session only"
  fi
}

# This session's record of a package, and the volume's of what `restore` brings
# back to later ones: never over mise's, which every session shares.
record_apk() {
  mkdir -p $ours && echo "apk $apk ${1#"$apk"-}" >"$mine"
  grep -q '^mise ' "$state" 2>/dev/null || cp "$mine" "$state"
}

# NAME[@VERSION].
split() {
  name=$1 version=
  [[ $1 != ?*@* ]] || name=${1%@*} version=${1##*@}
}

install_one() {
  local name version why='' said=''
  split "$1"
  case $name in
    -*) fail "$name is no tool's name"; return 1 ;;
  esac
  case $name in
    core:* | aqua:* | github:* | gitlab:* | ubi:* | http:*) ready "$name" ;;
    *:*) false ;;
  esac || {
    fail "$name: mise would build it, run another installer or lack what it needs: pkg takes what comes ready to run (core:node, python, go, bun, zig; aqua:, github:, gitlab:, ubi:, http:), or a name on its own (pkg install ${name##*[:/]})"
    return 1
  }
  names "$name"
  [ -z "$several" ] || { fail "several of Alpine's packages have $name, pkg install one of: $several"; return 1; }
  if known_to_mise; then
    by_mise "${version:-latest}" && return
    if [ -n "$version" ]; then
      # What it says for itself, else what mise printed.
      [ -n "$why" ] || { shown; why="mise can't give $name@$version here"; }
      fail "$why: nothing else was installed"
      return 1
    fi
    # What mise printed is told only if Alpine can't give it either.
    [ -n "$why" ] || { why="mise could not install it" said=$(shown 2>&1); }
    [ -n "$tty" ] || say "trying Alpine's package"
  else
    ! why=$(unfit) || [ -n "$tty" ] || say "$why"
    if [ -n "$version" ]; then
      fail "$name@$version: ${why:-mise has no $name here}, and Alpine's packages have one version each (pkg install $name)"
      return 1
    fi
  fi
  by_apk && return
  if [ -z "$tty" ]; then
    say "neither mise nor Alpine could give $name"
    return 1
  fi
  [ -z "$said" ] || echo "$said" >&2
  # No package has the name: one line says so, not apk's four. Without the
  # index, which apk could not fetch, it doesn't know.
  if grep -q '^WARNING: updating ' "$log" 2>/dev/null; then
    fail "$name: ${why:+$why, and }Alpine's packages could not be fetched: is there a network?"
  elif grep -q -F "$apk (no such package)" "$log" 2>/dev/null; then
    fail "$name: ${why:+$why, and }Alpine has no package of that name"
  else
    shown
    fail "$name: ${why:+$why, and }Alpine's package could not be installed"
  fi
  return 1
}

# For the session's offer (zshrc): what `pkg install` would take for a command,
# with neither the network nor a write: "mise TOOL", "apk PACKAGE", "several
# PACKAGE...", "no WHY" for a tool of mise's that this machine can't have, or
# nothing.
if [ "${1-}" = which ]; then
  LC_ALL=C
  [[ $# -eq 2 && $2 =~ ^[A-Za-z0-9_][A-Za-z0-9._+-]{0,63}$ ]] || exit 1
  # A package's name that `install` takes, and no command's.
  case $2 in ripgrep | nodejs | golang | bottom | neovim | postgresql | sqlite | awscli | aws-cli) exit 1 ;; esac
  KIRI_PKG_OFFERED=1
  names "$2"
  if [ -n "$several" ]; then echo "several $several"
  elif known_to_mise; then echo "mise $mise"
  # (Alpine's table has `java` under java-common, which is only the launcher.)
  elif [ "$2" = java ] || grep -q -F -x -e "$2 $apk" $table 2>/dev/null; then echo "apk $apk"
  elif why=$(unfit); then echo "no $why"
  elif [ -n "$mise" ] && spent; then echo "no mise's $mise did not run here"
  else exit 1; fi
  exit
fi
mkdir -p $tools/bin $tools/state $tools/apk 2>/dev/null && [ -w $tools ] || { fail "can't write $tools: pkg needs a session that is root"; exit 1; }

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
      case $name in -*) fail "$name is no tool's name"; code=1; continue ;; esac
      names "$name"
      # This session's package, else what mise keeps for all. A removal that
      # fails keeps its record, to try again.
      if [ -f "$mine" ]; then
        read -r _ package _ <"$mine"
        ! apk info -e "$package" >/dev/null || quiet "removing $name" apk del "$package" 9>&- || { shown; fail "$name was not removed"; code=1; continue; }
        rm -f "$mine"
      elif grep -q '^mise ' "$state" 2>/dev/null; then
        read -r _ package version <"$state"
        quiet "removing $name" mise uninstall "$package@$version" 9>&- || { shown; fail "$name was not removed"; code=1; continue; }
        forget
      else
        fail "pkg did not install $name"
        code=1
        continue
      fi
      echo "$good removed $name" >&2
    done
    exit $code
    ;;
  list | ls)
    for state in $tools/state/* $ours/*; do
      [ -f "$state" ] || continue
      read -r source package version <"$state"
      # The volume's record of a package is for `restore`, not of this session.
      [[ $source != apk || $state == "$ours"/* ]] || continue
      printf '%-14s %-5s %s %s\n' "${state##*/}" "$source" "$package" "$version"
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
      apk=$package
      if said=$(apk add --no-network --cache-dir $tools/apk "$package" 2>&1 9>&-); then
        record_apk "$(apk list --installed "$package" 2>/dev/null | head -n 1 | cut -d' ' -f1)"
      else
        say "could not bring back $package: $said"
      fi
    done
    ;;
  *)
    echo "$usage" >&2
    exit 2
    ;;
esac
