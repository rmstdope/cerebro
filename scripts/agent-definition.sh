# shellcheck shell=bash
# Sourced, never run. Which agent file a role runs from, and which skill a builder (cb-ua6d.1) or a UX
# agent (cb-lsbk.7) loads:
# `scripts/launch' starts the session by them and `scripts/launch-preflight' checks the file.
#
# Every builder runs from one agent definition, `agents/producer.md` (the `bugfixer` alias that also
# ran from it went with cb-ua6d.4; `scripts/roster` refuses that role word). The skill is not the
# agent's to choose from its own bead: the launcher names it in the prompt, from the bead's `bugfix'
# label, so a `bugfix' bead loads `fix-bug' and any other `produce-bead'.

agent_definition_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# `bugfix_label': which beads are bugs is the label policy's word, as it is `bead-kind's.
source "$agent_definition_dir/candidate-label-policy.sh"

# agent_definition_for ROLE: the basename of the agent file ROLE runs from - today every role's own.
agent_definition_for() {
  echo "$1"
}

# builder_skill_for_policy POLICY: the skill a builder of POLICY loads when there is no bead to read
# it from, or the bead could not be read. Returns 1, printing nothing, for a policy that builds nothing.
builder_skill_for_policy() {
  case "$1" in
    producer) echo produce-bead ;;
    *)        return 1 ;;
  esac
}

# builder_skill_for_bead JSON: `fix-bug' when the bead (`bd show --json', an object or a one-element
# array) carries the `bugfix' label, else `produce-bead'. Returns 1, printing nothing, on JSON it
# cannot read as a bead.
builder_skill_for_bead() {
  local bugfix
  bugfix="$(jq -r --arg label "$bugfix_label" '(if type=="array" then .[0] else . end)
                   | if type=="object" then ((.labels // []) | index($label) != null) else error("no bead") end' \
              <<<"$1" 2>/dev/null)" || return 1
  case "$bugfix" in
    true)  echo fix-bug ;;
    false) echo produce-bead ;;
    *)     return 1 ;;
  esac
}

# ux_skill_for_bead JSON EPIC_UX (cb-lsbk.7): `agree-epic' when the bead (`bd show --json', an object
# or a one-element array) is an `epic' and EPIC_UX - `project-conf epic_ux' - is `on', else
# `agree-experience'. With the gate off a childless epic is ordinary UX work, as it always was.
# Returns 1, printing nothing, on JSON it cannot read as a bead.
ux_skill_for_bead() {
  local type
  type="$(jq -r '(if type=="array" then .[0] else . end)
                 | if type=="object" then (.issue_type // "") else error("no bead") end' \
            <<<"$1" 2>/dev/null)" || return 1
  if [[ "$type" == epic && "$2" == on ]]; then
    echo agree-epic
  else
    echo agree-experience
  fi
}
