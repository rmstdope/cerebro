# shellcheck shell=bash
# Sourced, never run. How a role's routing policy takes the bead it is handed: `scripts/assign-bead`
# writes by it and `scripts/launch` words the session's prompt by it (cb-yb37).

# bead_mode_for_policy POLICY: `claim' or `assign'. Returns 1, printing nothing, for a policy that
# is handed no bead.
bead_mode_for_policy() {
  case "$1" in
    producer)          echo claim ;;
    ux)                echo assign ;;
    *)                 return 1 ;;
  esac
}
