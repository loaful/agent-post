#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FORMAL_DIR="$ROOT/formal"

find_tla_jar() {
    if [[ -n "${TLA2TOOLS_JAR:-}" && -f "${TLA2TOOLS_JAR}" ]]; then
        printf '%s\n' "$TLA2TOOLS_JAR"
        return 0
    fi
    if command -v mise >/dev/null 2>&1; then
        local mise_dir
        mise_dir="$(mise where http:tla2tools 2>/dev/null || true)"
        if [[ -n "$mise_dir" && -f "$mise_dir/tla2tools.jar" ]]; then
            printf '%s\n' "$mise_dir/tla2tools.jar"
            return 0
        fi
    fi
    local candidate
    for candidate in \
        "$HOME/.local/share/mise/installs/http-tla2tools/latest/tla2tools.jar" \
        "$HOME/.local/share/mise/installs/http-tla2tools/1.7.4/tla2tools.jar" \
        "/opt/homebrew/share/tla2tools/tla2tools.jar" \
        "/usr/local/share/tla2tools/tla2tools.jar"; do
        if [[ -f "$candidate" ]]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

run_tlc() {
    local model="$1"
    local spec="$FORMAL_DIR/$model.tla"
    local cfg="$FORMAL_DIR/$model.cfg"
    if [[ ! -f "$spec" || ! -f "$cfg" ]]; then
        echo "error: missing $spec or $cfg" >&2
        exit 2
    fi

    local workdir
    workdir="$(mktemp -d "${TMPDIR:-/tmp}/ap-tlc-${model}.XXXXXX")"
    trap 'rm -rf "$workdir"' RETURN

    echo "==> Model-checking $model"
    if [[ -n "$JAR" ]]; then
        java -XX:+UseParallelGC \
            -Dtlc2.tool.fp.FPSet.impl=tlc2.tool.fp.OffHeapDiskFPSet \
            -cp "$JAR" tlc2.TLC \
            -cleanup \
            -metadir "$workdir" \
            -workers "${TLC_WORKERS:-4}" \
            -fp 0 \
            -config "$cfg" \
            "$spec"
    else
        tlc -cleanup \
            -metadir "$workdir" \
            -workers "${TLC_WORKERS:-4}" \
            -fp 0 \
            -config "$cfg" \
            "$spec"
    fi
}

JAR=""
if JAR="$(find_tla_jar)"; then
    if ! command -v java >/dev/null 2>&1; then
        echo "error: java is required to run $JAR" >&2
        exit 2
    fi
    echo "TLC jar: $JAR"
elif ! command -v tlc >/dev/null 2>&1; then
    echo "error: TLC not found. Set TLA2TOOLS_JAR or install tla2tools.jar (e.g. via mise)." >&2
    exit 2
fi

MODELS=("$@")
if [[ ${#MODELS[@]} -eq 0 ]]; then
    MODELS=("ApAttentionKernel" "ApOperatorRecovery")
fi

for model in "${MODELS[@]}"; do
    run_tlc "$model"
done

echo "ALL FORMAL MODELS PASSED (${MODELS[*]})."
