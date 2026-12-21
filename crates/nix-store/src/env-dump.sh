# shellcheck shell=bash
set -e
if [ -e "$NIX_ATTRS_SH_FILE" ]; then source "$NIX_ATTRS_SH_FILE"; fi
export IN_NIX_SHELL=impure
export dontAddDisableDepTrack=1
if [[ -n $stdenv ]]; then source "$stdenv/setup"; fi

__envDumpVariables=$(declare -p)
__envDumpFunctions=$(declare -F)

if [ -e "$NIX_ATTRS_SH_FILE" ]; then
  __envDumpOutputs=("${outputs[@]}")
else
  __envDumpOutputs=()
  for __envDumpName in $outputs; do
    __envDumpOutputs+=("${!__envDumpName}")
  done
fi

{
  while IFS= read -r __envDumpLine; do
    [[ $__envDumpLine =~ ^declare\ -([^ ]+)\ ([A-Za-z_][A-Za-z0-9_]*) ]] || continue
    __envDumpFlags=${BASH_REMATCH[1]}
    __envDumpName=${BASH_REMATCH[2]}
    printf 'v\0%s\0%s\0' "$__envDumpFlags" "$__envDumpName"
    if [[ $__envDumpFlags == *A* ]]; then
      eval "__envDumpKeys=(\"\${!$__envDumpName[@]}\")"
      printf '%s\0' "${#__envDumpKeys[@]}"
      for __envDumpKey in "${__envDumpKeys[@]}"; do
        eval "__envDumpValue=\${$__envDumpName[\$__envDumpKey]}"
        printf '%s\0%s\0' "$__envDumpKey" "$__envDumpValue"
      done
    elif [[ $__envDumpFlags == *a* ]]; then
      eval "__envDumpValues=(\"\${$__envDumpName[@]}\")"
      printf '%s\0' "${#__envDumpValues[@]}"
      for __envDumpValue in "${__envDumpValues[@]}"; do
        printf '%s\0' "$__envDumpValue"
      done
    else
      printf '%s\0' "${!__envDumpName-}"
    fi
  done <<<"$__envDumpVariables"

  while IFS= read -r __envDumpLine; do
    [[ $__envDumpLine =~ ^declare\ -([^ ]+)\ (.+)$ ]] || continue
    printf 'f\0%s\0%s\0%s\0' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "$(declare -f "${BASH_REMATCH[2]}")"
  done <<<"$__envDumpFunctions"

  if [ -e "$NIX_ATTRS_SH_FILE" ]; then
    printf 's\0%s\0%s\0' "$(<"$NIX_ATTRS_SH_FILE")" "$(<"$NIX_ATTRS_JSON_FILE")"
  fi
} >"${__envDumpOutputs[0]}"

for __envDumpOutput in "${__envDumpOutputs[@]:1}"; do
  : >>"$__envDumpOutput"
done
