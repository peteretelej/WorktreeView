#!/usr/bin/env bash
set -Eeuo pipefail
export LC_ALL=C

readonly termination_grace_seconds=5
readonly preflight_limit_ms=30000

now_ms() {
  local seconds=${EPOCHREALTIME%.*}
  local micros=${EPOCHREALTIME#*.}
  printf '%d\n' "$((10#$seconds * 1000 + 10#$micros / 1000))"
}

preflight_deadline_ms=$(($(now_ms) + preflight_limit_ms))
run_preflight() {
  local remaining_ms timeout_seconds
  remaining_ms=$((preflight_deadline_ms - $(now_ms)))
  timeout_seconds=$(((remaining_ms - termination_grace_seconds * 1000) / 1000))
  (( timeout_seconds > 0 )) || return 124
  timeout --signal=TERM --kill-after="${termination_grace_seconds}s" "${timeout_seconds}s" "$@"
}

# Windows hosts run the runner from Git Bash (an MSYS-family host) where host
# paths and engine arguments need explicit conversion handling. Detect the
# host once; every Windows-specific branch below keys on msys_host.
msys_host=0
case $(uname -s) in
  MINGW*|MSYS*|CYGWIN*)
    if ! command -v cygpath >/dev/null 2>&1; then
      printf 'cygpath is required on an MSYS-family host but was not found on PATH\n' >&2
      exit 2
    fi
    msys_host=1
    ;;
esac

uid=$EUID
if ! gid=$(run_preflight id -g); then
  printf 'failed to determine the effective GID within the preflight deadline\n' >&2
  exit 2
fi
if (( uid == 0 || gid == 0 )); then
  printf 'desktop tests must run as a non-root UID and GID\n' >&2
  exit 2
fi

if (( $# != 1 )); then
  printf 'usage: npm run test:desktop -- <absolute-self-contained-fixture-path>\n' >&2
  exit 2
fi

# Container engine selection: WORKTREEVIEW_E2E_RUNTIME pins docker or
# podman; unset prefers docker and falls back to podman, so a host with a
# single engine runs unqualified.
case ${WORKTREEVIEW_E2E_RUNTIME:-} in
  docker|podman)
    engine=$WORKTREEVIEW_E2E_RUNTIME ;;
  "")
    if command -v docker >/dev/null 2>&1; then
      engine=docker
    elif command -v podman >/dev/null 2>&1; then
      engine=podman
    else
      printf 'no container engine found; install docker or podman, or set WORKTREEVIEW_E2E_RUNTIME\n' >&2
      exit 2
    fi ;;
  *)
    printf 'WORKTREEVIEW_E2E_RUNTIME must be docker or podman\n' >&2
    exit 2 ;;
esac
if ! command -v "$engine" >/dev/null 2>&1; then
  printf 'the %s CLI was not found on PATH\n' "$engine" >&2
  exit 2
fi

# NUL cannot occur inside a Bash argument.
fixture_input=$1
if (( msys_host )); then
  # MSYS hosts additionally accept Windows drive forms (D:\repo, D:/repo);
  # the drive-letter separator is the only permitted colon, so scan the
  # remainder for colons. Drive-relative, UNC, and extended-length forms
  # stay rejected.
  fixture_drive_form=0
  fixture_colon_scan=$fixture_input
  if [[ "$fixture_colon_scan" =~ ^[A-Za-z]:[\\/] ]]; then
    fixture_drive_form=1
    fixture_colon_scan=${fixture_colon_scan:2}
  fi
  if [[ "$fixture_input" != /* && "$fixture_drive_form" == 0 ]] ||
    [[ "$fixture_input" == *$'\r'* || "$fixture_input" == *$'\n'* ]] ||
    [[ "$fixture_colon_scan" == *:* ]]; then
    printf 'fixture must be an absolute path without CR, LF, or colon\n' >&2
    exit 2
  fi
else
  if [[ "$fixture_input" != /* || "$fixture_input" == *$'\r'* || "$fixture_input" == *$'\n'* || "$fixture_input" == *:* ]]; then
    printf 'fixture must be an absolute path without CR, LF, or colon\n' >&2
    exit 2
  fi
fi
if [[ ! -d "$fixture_input" ]]; then
  printf 'fixture must be an existing directory\n' >&2
  exit 2
fi
fixture_canonicalize_input=$fixture_input
if (( msys_host )); then
  # realpath -e preserves the input path family (Windows-form input yields
  # D:/..., not /d/...), so normalize to the MSYS form before canonicalizing.
  if ! fixture_canonicalize_input=$(run_preflight cygpath -u -- "$fixture_input"); then
    printf 'failed to normalize the fixture path within the preflight deadline\n' >&2
    exit 2
  fi
fi
if ! fixture=$(run_preflight realpath -e -- "$fixture_canonicalize_input"); then
  printf 'failed to canonicalize the fixture within the preflight deadline\n' >&2
  exit 2
fi
if [[ "$fixture" != /* || "$fixture" == *$'\r'* || "$fixture" == *$'\n'* || "$fixture" == *:* ]]; then
  printf 'canonical fixture path contains a rejected delimiter\n' >&2
  exit 2
fi

if ! git_home=$(run_preflight mktemp -d "${TMPDIR:-/tmp}/worktreeview-e2e-home.XXXXXX"); then
  printf 'failed to create the isolated Git home within the preflight deadline\n' >&2
  exit 2
fi
iidfile=
container_id=
container_name=
image_id=
resource_nonce=
engine_resources_possible=0
container_create_started=0
run_dir=
run_dir_owned=0
runner_log=
build_ms=0
runtime_ms=0
cleanup_ms=0

finalize_evidence() {
  local status=0 total_size du_output file size name
  if [[ -n "$iidfile" ]]; then rm -f -- "$iidfile" || status=1; fi
  rm -rf -- "$git_home" || status=1
  if (( run_dir_owned )) && [[ -d "$run_dir" ]]; then
    printf '{"build_ms":%s,"runtime_ms":%s,"cleanup_ms":%s}\n' \
      "$build_ms" "$runtime_ms" "$cleanup_ms" >"$run_dir/timings.json" || status=1
    # The container writes the transcript until cleanup stops it, so the
    # transcript is bounded here, on every exit path, not only after a
    # passing suite.
    file="$run_dir/wdio-run.log"
    if [[ -e "$file" ]] && (( $(stat -c %s -- "$file") > 3145728 )); then
      tail -c 3145728 -- "$file" >"$file.tmp" && mv -- "$file.tmp" "$file" || status=1
    fi
    for name in runner.log wdio-run.log backend.log timings.json container-inspect.json worktreeview.png; do
      file="$run_dir/$name"
      if [[ -e "$file" ]]; then
        if size=$(stat -c %s -- "$file"); then
          case "$name" in
            # The runner log carries the build output and the suite's own
            # markers; wdio-run.log carries the webdriver transcript, trimmed
            # to its bound just above. Both grow with the suite, so both stay
            # bounded at 3 MiB.
            runner.log) (( size <= 3145728 )) || status=1 ;;
            wdio-run.log) (( size <= 3145728 )) || status=1 ;;
            backend.log) (( size <= 1048576 )) || status=1 ;;
            timings.json|container-inspect.json) (( size <= 262144 )) || status=1 ;;
            worktreeview.png) (( size > 0 && size <= 5242880 )) || status=1 ;;
          esac
        else
          status=1
        fi
      fi
    done
    for file in "$run_dir"/*; do
      [[ -e "$file" || -L "$file" ]] || continue
      case ${file##*/} in
        runner.log|wdio-run.log|backend.log|timings.json|container-inspect.json|worktreeview.png) ;;
        *) status=1; rm -rf -- "$file" || status=1 ;;
      esac
    done
    if du_output=$(du -sb -- "$run_dir"); then
      total_size=${du_output%%$'\t'*}
      [[ "$total_size" =~ ^[0-9]+$ ]] && (( total_size <= 8388608 )) || status=1
    else
      status=1
    fi
  fi
  return "$status"
}

run_cleanup_engine() {
  local cleanup_resource_deadline_ms=$1
  shift
  local remaining_ms timeout_seconds
  remaining_ms=$((cleanup_resource_deadline_ms - $(now_ms)))
  timeout_seconds=$(((remaining_ms - termination_grace_seconds * 1000) / 1000))
  (( timeout_seconds > 10 )) && timeout_seconds=10
  (( timeout_seconds > 0 )) || return 124
  if (( msys_host )); then
    # MSYS rewrites the anchored container-name filter (name=^/...$) into a
    # Windows path that silently matches nothing, which would strand the
    # run's labeled resources. None of these arguments need conversion, for
    # either engine.
    env MSYS2_ARG_CONV_EXCL='*' \
      timeout --signal=TERM --kill-after="${termination_grace_seconds}s" "${timeout_seconds}s" "$@"
  else
    timeout --signal=TERM --kill-after="${termination_grace_seconds}s" "${timeout_seconds}s" "$@"
  fi
}

remove_owned_container() {
  local cleanup_resource_deadline_ms=$1
  local output candidate inspected inspected_id inspected_run inspected_nonce
  # Docker stores container names with a leading slash in its API view;
  # podman does not, so the anchored name filter differs by engine.
  local name_filter="name=^/${container_name}$"
  if [[ "$engine" == podman ]]; then
    name_filter="name=^${container_name}$"
  fi
  if ! output=$(run_cleanup_engine "$cleanup_resource_deadline_ms" "$engine" container ls --all --quiet --no-trunc \
    --filter "$name_filter" \
    --filter "label=com.worktreeview.e2e.run-id=$run_id" \
    --filter "label=com.worktreeview.e2e.resource-nonce=$resource_nonce"); then
    return 1
  fi
  if [[ -z "$output" ]]; then
    container_id=
    container_name=
    return 0
  fi
  [[ "$output" != *$'\n'* && "$output" =~ ^[0-9a-f]{64}$ ]] || return 1
  candidate=$output
  if ! inspected=$(run_cleanup_engine "$cleanup_resource_deadline_ms" "$engine" container inspect --format \
    '{{.Id}}|{{index .Config.Labels "com.worktreeview.e2e.run-id"}}|{{index .Config.Labels "com.worktreeview.e2e.resource-nonce"}}' "$candidate"); then
    return 1
  fi
  IFS='|' read -r inspected_id inspected_run inspected_nonce <<<"$inspected"
  [[ "$inspected_id" == "$candidate" && "$inspected_run" == "$run_id" && "$inspected_nonce" == "$resource_nonce" ]] || return 1
  container_id=$candidate
  run_cleanup_engine "$cleanup_resource_deadline_ms" "$engine" container rm -f -- "$container_id" >/dev/null 2>&1
}

remove_owned_images() {
  local cleanup_resource_deadline_ms=$1
  local output candidate inspected inspected_id inspected_run inspected_nonce status=0
  local -a candidates=()
  if ! output=$(run_cleanup_engine "$cleanup_resource_deadline_ms" "$engine" image ls --all --quiet --no-trunc \
    --filter "label=com.worktreeview.e2e.run-id=$run_id" \
    --filter "label=com.worktreeview.e2e.resource-nonce=$resource_nonce"); then
    return 1
  fi
  if [[ -z "$output" ]]; then
    image_id=
    images_resolved=1
    return 0
  fi
  images_resolved=0
  mapfile -t candidates <<<"$output"
  for candidate in "${candidates[@]}"; do
    [[ "$candidate" =~ ^sha256:[0-9a-f]{64}$ ]] || return 1
    if ! inspected=$(run_cleanup_engine "$cleanup_resource_deadline_ms" "$engine" image inspect --format \
      '{{.Id}}|{{index .Config.Labels "com.worktreeview.e2e.run-id"}}|{{index .Config.Labels "com.worktreeview.e2e.resource-nonce"}}' "$candidate"); then
      status=1
      continue
    fi
    IFS='|' read -r inspected_id inspected_run inspected_nonce <<<"$inspected"
    # Podman's image inspect reports .Id without the sha256: prefix its own
    # image ls uses; normalize to the candidate's form before comparing.
    if [[ "$engine" == podman && "$inspected_id" != sha256:* ]]; then
      inspected_id="sha256:$inspected_id"
    fi
    if [[ "$inspected_id" != "$candidate" || "$inspected_run" != "$run_id" || "$inspected_nonce" != "$resource_nonce" ]]; then
      status=1
      continue
    fi
    image_id=$candidate
    run_cleanup_engine "$cleanup_resource_deadline_ms" "$engine" image rm -- "$candidate" >/dev/null 2>&1 || status=1
  done
  return "$status"
}

cleanup() {
  local original_status=$?
  local cleanup_start cleanup_end cleanup_deadline cleanup_resource_deadline remaining_ms timeout_seconds resources_resolved images_resolved
  trap - EXIT
  set +e
  cleanup_start=$(now_ms)
  cleanup_deadline=$((cleanup_start + 120000))
  cleanup_resource_deadline=$((cleanup_deadline - 30000))
  if (( engine_resources_possible )); then
    resources_resolved=0
    images_resolved=0
    while (( $(now_ms) < cleanup_resource_deadline )); do
      if (( container_create_started )) && [[ -n "$container_name" ]]; then
        remove_owned_container "$cleanup_resource_deadline" || true
      fi
      remove_owned_images "$cleanup_resource_deadline" || true
      if { (( ! container_create_started )) || [[ -z "$container_name" ]]; } && (( images_resolved )); then
        resources_resolved=1
        break
      fi
      sleep 1
    done
    (( resources_resolved )) || original_status=1
  fi
  cleanup_ms=$(($(now_ms) - cleanup_start))
  remaining_ms=$((cleanup_deadline - $(now_ms)))
  timeout_seconds=$(((remaining_ms - 6000) / 1000))
  if (( timeout_seconds > 0 )); then
    export iidfile git_home run_dir run_dir_owned build_ms runtime_ms cleanup_ms
    export -f finalize_evidence
    timeout --signal=TERM --kill-after=5s "${timeout_seconds}s" bash -c finalize_evidence
    if (( $? != 0 )); then original_status=1; fi
  else
    original_status=1
  fi
  cleanup_end=$(now_ms)
  (( cleanup_end <= cleanup_deadline )) || original_status=1
  exit "$original_status"
}
trap cleanup EXIT

git_env=(env HOME="$git_home" GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null)
if ! inside_work_tree=$(run_preflight "${git_env[@]}" git -C "$fixture" rev-parse --is-inside-work-tree 2>/dev/null); then
  printf 'fixture is not a Git work tree\n' >&2
  exit 2
fi
if ! top_level=$(run_preflight "${git_env[@]}" git -C "$fixture" rev-parse --show-toplevel 2>/dev/null); then
  printf 'fixture has no work-tree root\n' >&2
  exit 2
fi
if ! git_dir=$(run_preflight "${git_env[@]}" git -C "$fixture" rev-parse --absolute-git-dir 2>/dev/null); then
  printf 'fixture has no Git metadata\n' >&2
  exit 2
fi
if ! common_dir=$(run_preflight "${git_env[@]}" git -C "$fixture" rev-parse --path-format=absolute --git-common-dir 2>/dev/null); then
  printf 'fixture has no Git common directory\n' >&2
  exit 2
fi
if (( msys_host )); then
  # git rev-parse returns Windows-form paths (D:/...) for MSYS-form -C
  # arguments; convert the outputs so the exact comparisons below see one
  # path family instead of weakening them.
  if ! top_level=$(cygpath -u -- "$top_level") ||
    ! git_dir=$(cygpath -u -- "$git_dir") ||
    ! common_dir=$(cygpath -u -- "$common_dir"); then
    printf 'failed to normalize the fixture Git paths\n' >&2
    exit 2
  fi
fi
[[ "$inside_work_tree" == "true" ]] || { printf 'bare repositories are not supported\n' >&2; exit 2; }
[[ "$top_level" == "$fixture" ]] || { printf 'fixture must be the repository top level\n' >&2; exit 2; }
case "$git_dir" in
  "$fixture"|"$fixture"/*) ;;
  *) printf 'Git metadata must be inside the fixture\n' >&2; exit 2 ;;
esac
case "$common_dir" in
  "$fixture"|"$fixture"/*) ;;
  *) printf 'Git common metadata must be inside the fixture\n' >&2; exit 2 ;;
esac

if ! run_timestamp=$(run_preflight date -u +%Y%m%dT%H%M%S%N); then
  printf 'failed to create a run timestamp within the preflight deadline\n' >&2
  exit 2
fi
run_id=${WORKTREEVIEW_E2E_RUN_ID:-"run-$run_timestamp-$$-$RANDOM"}
if [[ ! "$run_id" =~ ^[A-Za-z0-9._-]+$ ]]; then
  printf 'WORKTREEVIEW_E2E_RUN_ID must match [A-Za-z0-9._-]+\n' >&2
  exit 2
fi
resource_nonce="$run_timestamp-$$-$RANDOM"
container_name="worktreeview-e2e-$resource_nonce"
force_failure=${WORKTREEVIEW_E2E_FORCE_FAILURE:-}
if [[ -n "$force_failure" && "$force_failure" != 1 ]]; then
  printf 'WORKTREEVIEW_E2E_FORCE_FAILURE may only be 1\n' >&2
  exit 2
fi

artifact_parent=artifacts/tauri-e2e
if [[ -L "$artifact_parent" ]]; then
  printf 'artifact parent may not be a symlink\n' >&2
  exit 2
fi
run_preflight mkdir -p -- "$artifact_parent"
run_dir="$artifact_parent/$run_id"
if [[ -e "$run_dir" || -L "$run_dir" ]]; then
  printf 'artifact run directory already exists\n' >&2
  exit 2
fi
run_preflight mkdir -- "$run_dir"
run_dir_owned=1
run_dir_abs=$(run_preflight realpath -e -- "$run_dir")
if (( msys_host )); then
  if ! run_dir_abs=$(run_preflight cygpath -u -- "$run_dir_abs"); then
    printf 'failed to normalize the artifacts path within the preflight deadline\n' >&2
    exit 2
  fi
fi
runner_log="$run_dir/runner.log"
: >"$runner_log"
: >"$run_dir/backend.log"
printf 'Artifacts: %s\n' "$run_dir_abs"
printf 'Artifacts: %s\n' "$run_dir_abs" >>"$runner_log"

if ! iidfile=$(run_preflight mktemp "${TMPDIR:-/tmp}/worktreeview-e2e-iid.XXXXXX"); then
  printf 'failed to create the image ID file within the preflight deadline\n' >&2
  exit 2
fi
trap cleanup EXIT

# Single host-path normalization point: on MSYS hosts derive the Windows-form
# strings once (forward slashes avoid backslash-escaping hazards; both
# engines accept the form) for every engine argument carrying a host path.
# Shell and Git operations keep using the MSYS-internal forms.
fixture_mount_source=$fixture
artifacts_mount_source=$run_dir_abs
iidfile_engine=$iidfile
if (( msys_host )); then
  if ! fixture_mount_source=$(cygpath -m -- "$fixture") ||
    ! artifacts_mount_source=$(cygpath -m -- "$run_dir_abs") ||
    ! iidfile_engine=$(cygpath -m -- "$iidfile"); then
    printf 'failed to derive Windows-form engine paths\n' >&2
    exit 2
  fi
fi

run_preflight \
  "$engine" info >/dev/null
if [[ "$engine" == docker ]]; then
  # BuildKit is the Docker-side build frontend; podman's native build has
  # no separate frontend CLI to probe.
  run_preflight \
    docker buildx version >/dev/null
fi

# 30s preflight + 30m5s build + 10m5s runtime + 2m cleanup = 42m40s.
engine_resources_possible=1

bounded_stream() {
  local line count bytes overflow=0 tail_file="$runner_log.tail"
  bytes=$(stat -c %s -- "$runner_log") || return
  while IFS= read -r line || [[ -n "$line" ]]; do
    printf '%s\n' "$line" || return
    count=$((${#line} + 1))
    if (( count > 3145728 )); then
      printf '%s\n' "$line" | tail -c 3145728 >"$tail_file" || return
      mv -- "$tail_file" "$runner_log" || return
      bytes=3145728
      overflow=1
    elif (( bytes + count <= 3145728 )); then
      printf '%s\n' "$line" >>"$runner_log" || return
      bytes=$((bytes + count))
    else
      printf '%s\n' "$line" >>"$runner_log" || return
      tail -c 3145728 -- "$runner_log" >"$tail_file" || return
      mv -- "$tail_file" "$runner_log" || return
      bytes=3145728
      overflow=1
    fi
  done
  bytes=$(stat -c %s -- "$runner_log") || return
  if (( bytes > 3145728 )); then
    tail -c 3145728 -- "$runner_log" >"$tail_file" || return
    mv -- "$tail_file" "$runner_log" || return
    overflow=1
  fi
  (( overflow == 0 ))
}

build_start=$(now_ms)
build_cmd=(
  timeout --signal=TERM --kill-after=5s 30m
)
if [[ "$engine" == docker ]]; then
  build_cmd+=(env DOCKER_BUILDKIT=1 docker buildx build --load)
else
  # podman build writes straight to its local store, so there is no --load
  # step and no BuildKit env to set.
  build_cmd+=("$engine" build)
fi
build_cmd+=(
  --iidfile "$iidfile_engine"
  --label "com.worktreeview.e2e.run-id=$run_id"
  --label "com.worktreeview.e2e.resource-nonce=$resource_nonce"
  -f e2e/Dockerfile .
)
set +e
"${build_cmd[@]}" 2>&1 | bounded_stream
build_status=("${PIPESTATUS[@]}")
set -e
build_ms=$(($(now_ms) - build_start))
mapfile -t iid_lines <"$iidfile"
if (( ${#iid_lines[@]} == 1 )) && [[ ${iid_lines[0]} =~ ^sha256:[0-9a-f]{64}$ ]]; then
  image_id=${iid_lines[0]}
fi
if (( build_status[0] != 0 || build_status[1] != 0 )); then
  printf 'desktop image build failed or exceeded its log/deadline bound\n' >&2
  exit 1
fi

container_deadline_ms=$(($(now_ms) + 600000))
run_with_container_deadline() {
  local remaining_ms remaining_seconds
  remaining_ms=$((container_deadline_ms - $(now_ms)))
  (( remaining_ms > 0 )) || return 124
  remaining_seconds=$((remaining_ms / 1000))
  (( remaining_seconds > 0 )) || return 124
  timeout --signal=TERM --kill-after=5s "${remaining_seconds}s" "$@"
}

if [[ -z "$image_id" ]]; then
  printf 'the build did not produce one immutable image ID\n' >&2
  exit 1
fi
image_inspect=("$engine" image inspect "$image_id")
run_with_container_deadline "${image_inspect[@]}" >/dev/null
image_label=("$engine" image inspect --format '{{ index .Config.Labels "com.worktreeview.e2e.run-id" }}' "$image_id")
[[ $(run_with_container_deadline "${image_label[@]}") == "$run_id" ]] || { printf 'image ownership label mismatch\n' >&2; exit 1; }
image_nonce=("$engine" image inspect --format '{{ index .Config.Labels "com.worktreeview.e2e.resource-nonce" }}' "$image_id")
[[ $(run_with_container_deadline "${image_nonce[@]}") == "$resource_nonce" ]] || { printf 'image ownership nonce mismatch\n' >&2; exit 1; }

create_cmd=(
  "$engine" container create
  --name "$container_name"
  --label "com.worktreeview.e2e.run-id=$run_id"
  --label "com.worktreeview.e2e.resource-nonce=$resource_nonce"
  --network none
  --cap-drop ALL
  --security-opt no-new-privileges:true
  --cpus 2
  --memory 4g
  --pids-limit 512
  --shm-size 1g
  --user "$uid:$gid"
  --volume "$fixture_mount_source:/fixtures/worktreeview:ro"
  --volume "$artifacts_mount_source:/artifacts:rw"
  --env "WORKTREEVIEW_E2E_RUN_ID=$run_id"
)
if [[ "$force_failure" == 1 ]]; then
  create_cmd+=(--env WORKTREEVIEW_E2E_FORCE_FAILURE=1)
fi
if (( msys_host )); then
  # Windows bind mounts surface as root-owned inside the Docker Desktop or
  # Podman machine VM, so git in the container would reject the read-only
  # fixture as dubious-ownership for any non-root runtime user. Allow-list the
  # container fixture path through Git's environment config; system and
  # global config stay neutralized and hooks stay neutralized by the suite.
  create_cmd+=(
    --env GIT_CONFIG_COUNT=1
    --env GIT_CONFIG_KEY_0=safe.directory
    --env GIT_CONFIG_VALUE_0=/fixtures/worktreeview
  )
fi
if [[ "$engine" == podman ]]; then
  # Podman writes a real passwd entry for the numeric runtime user on every
  # version, shadowing the entry the image's NSS module synthesizes for the
  # suite's ssh profile, but its --passwd opt-out is only accepted on
  # container create since 6.2. Shape the written entry to match what the
  # module synthesizes; podman substitutes $UID/$GID, so bash must not
  # expand them. Docker writes no entry and the module alone provides it.
  create_cmd+=(
    --passwd-entry 'e2e:x:$UID:$GID:worktreeview e2e runtime user:/tmp/worktreeview-e2e-home:/bin/sh'
  )
  if [[ $(run_with_container_deadline "$engine" info --format '{{.Host.Security.Rootless}}') == true ]]; then
    # Rootless Podman remaps the explicit non-root user to subordinate host
    # IDs that own nothing on the bind mounts; keep-id pins the container
    # user to the invoking IDs so the fixture and artifacts paths stay
    # usable. Rootful engines have no such remap and keep today's command.
    create_cmd+=(--userns=keep-id)
  fi
fi
create_cmd+=("$image_id")
if (( msys_host )); then
  # Blanket MSYS argument-conversion exclusion for exactly this invocation:
  # its arguments carry POSIX-form container paths (/fixtures/...,
  # /artifacts) that MSYS would otherwise rewrite. An env prefix scopes the
  # variable to the child process; an inline VAR=v assignment on the
  # run_with_container_deadline wrapper call could persist in the shell.
  create_cmd=(env MSYS2_ARG_CONV_EXCL='*' "${create_cmd[@]}")
fi
container_create_started=1
created_id=$(run_with_container_deadline "${create_cmd[@]}")
[[ "$created_id" =~ ^[0-9a-f]{64}$ ]] || { printf 'the engine returned an invalid container ID\n' >&2; exit 1; }
container_id=$created_id

inspect_cmd=("$engine" container inspect "$container_id")
inspect_json=$(run_with_container_deadline "${inspect_cmd[@]}")
if (( ${#inspect_json} > 262144 )); then
  printf 'container inspection exceeded 256 KiB\n' >&2
  exit 1
fi
printf '%s\n' "$inspect_json" >"$run_dir/container-inspect.json"
node - "$run_dir/container-inspect.json" "$fixture_mount_source" "$artifacts_mount_source" "$uid" "$gid" "$image_id" "$run_id" "$resource_nonce" "$msys_host" "$engine" <<'NODE'
const fs = require("node:fs");
const [inspectPath, fixture, artifacts, uid, gid, imageId, runId, resourceNonce, msysHost, engine] = process.argv.slice(2);
// Engine daemons may report mount sources in a different form than the CLI
// sent: Docker Desktop translates through /run/desktop/mnt/host/<drive>/...
// and Podman machines through /mnt/<drive>/.... On MSYS hosts only,
// normalize both sides before comparing; Linux stays an exact comparison.
const normalizeHostPath = (value) => {
  let path = value.replace(/\\/g, "/");
  const desktop = path.match(/^\/run\/desktop\/mnt\/host\/([A-Za-z])\/(.*)$/);
  if (desktop) path = `${desktop[1].toLowerCase()}:/${desktop[2]}`;
  const machine = path.match(/^\/mnt\/([A-Za-z])\/(.*)$/);
  if (machine) path = `${machine[1].toLowerCase()}:/${machine[2]}`;
  path = path.replace(/^([A-Za-z]):/, (drive) => drive.toLowerCase());
  while (path.length > 1 && path.endsWith("/")) path = path.slice(0, -1);
  return path;
};
const sameMountSource = (reported, expected) =>
  msysHost === "1" ? normalizeHostPath(reported) === normalizeHostPath(expected) : reported === expected;
// Podman reports the requested no-new-privileges state without its ":true"
// value, expresses "cap-drop ALL" as the concrete list of dropped default
// capabilities, and returns .Image without the sha256: prefix.
const DEFAULT_CAPABILITIES = [
  "CAP_CHOWN", "CAP_DAC_OVERRIDE", "CAP_FOWNER", "CAP_FSETID", "CAP_KILL",
  "CAP_NET_BIND_SERVICE", "CAP_SETFCAP", "CAP_SETGID", "CAP_SETPCAP", "CAP_SETUID", "CAP_SYS_CHROOT",
];
const parsed = JSON.parse(fs.readFileSync(inspectPath, "utf8"));
if (!Array.isArray(parsed) || parsed.length !== 1) throw new Error("expected one container inspection");
const item = parsed[0];
const host = item.HostConfig;
if (host.NetworkMode !== "none") throw new Error("network mode");
const capabilityDropped = engine === "podman"
  ? DEFAULT_CAPABILITIES.every((capability) => host.CapDrop?.includes(capability))
  : host.CapDrop?.includes("ALL");
if (!capabilityDropped) throw new Error("capability drop");
const noNewPrivileges = engine === "podman"
  ? host.SecurityOpt?.includes("no-new-privileges")
  : host.SecurityOpt?.includes("no-new-privileges:true");
if (!noNewPrivileges) throw new Error("security option");
if (host.NanoCpus !== 2_000_000_000) throw new Error("CPU limit");
if (host.Memory !== 4 * 1024 ** 3) throw new Error("memory limit");
if (host.PidsLimit !== 512) throw new Error("PID limit");
if (host.ShmSize !== 1024 ** 3) throw new Error("shared-memory limit");
if (item.Config.User !== `${uid}:${gid}` || uid === "0" || gid === "0") throw new Error("effective user");
if (engine === "podman") {
  if (!/^[0-9a-f]{64}$/.test(item.Image) || item.Image !== imageId.replace(/^sha256:/, "")) throw new Error("immutable image");
} else {
  if (!/^sha256:[0-9a-f]{64}$/.test(item.Image) || item.Image !== imageId) throw new Error("immutable image");
}
if (item.Config.Labels?.["com.worktreeview.e2e.run-id"] !== runId) throw new Error("container ownership");
if (item.Config.Labels?.["com.worktreeview.e2e.resource-nonce"] !== resourceNonce) throw new Error("container ownership nonce");
if (item.Mounts.length !== 2) throw new Error("unexpected mount count");
const fixtureMount = item.Mounts.find((mount) => mount.Destination === "/fixtures/worktreeview");
const artifactMount = item.Mounts.find((mount) => mount.Destination === "/artifacts");
if (!fixtureMount || !sameMountSource(fixtureMount.Source, fixture) || fixtureMount.RW !== false) throw new Error("fixture mount");
if (!artifactMount || !sameMountSource(artifactMount.Source, artifacts) || artifactMount.RW !== true) throw new Error("artifact mount");
for (const mount of item.Mounts) {
  if (/docker\.sock|\.X11-unix|wayland|\.ssh|credentials/i.test(`${mount.Source}\n${mount.Destination}`)) {
    throw new Error("forbidden mount");
  }
}
NODE

rm -f -- "$iidfile"
iidfile=
runtime_start=$(now_ms)
# The suite logs inside the container (see the image CMD): the engine's
# attached stdout relay has been observed to stall mid-run on Windows
# podman, wedging the suite when its output blocks and reporting an
# unreliable exit code. Run detached and read the code back from the
# engine's own state instead.
if ! run_with_container_deadline "$engine" container start "$container_id" >/dev/null; then
  printf 'failed to start the desktop suite container\n' >&2
  exit 1
fi
suite_exit=$(run_with_container_deadline "$engine" container wait "$container_id") || {
  printf 'desktop suite failed or exceeded its log/deadline bound\n' >&2
  exit 1
}
runtime_ms=$(($(now_ms) - runtime_start))
if [[ "$suite_exit" != "0" ]]; then
  printf 'desktop suite failed or exceeded its log/deadline bound\n' >&2
  exit 1
fi
