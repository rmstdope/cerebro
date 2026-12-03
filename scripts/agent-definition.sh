# shellcheck shell=bash
# Sourced, never run. Which agent file a role runs from, and which skill a builder loads (cb-ua6d.1):
# `scripts/launch' starts the session by them and `scripts/launch-preflight' checks the file.
#
# Every builder runs from one agent definition, `agents/producer.md`, and a roster row still saying
# the retired `bugfixer` runs it as a producer (cb-ua6d.3; the alias goes with cb-ua6d.4). The skill
# is not the agent's to choose from its own bead: the launcher names it in the prompt, from the
# bead's `bugfix' label, so a `bugfix' bead loads `fix-bug' and any other `produce-bead'.

# agent_definition_for ROLE: the basename of the agent file ROLE runs from.
agent_definition_for() {
  case "$1" in
    bugfixer) echo producer ;;
    *)        echo "$1" ;;
  esac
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
  bugfix="$(jq -r '(if type=="array" then .[0] else . end)
                   | if type=="object" then ((.labels // []) | index("bugfix") != null) else error("no bead") end' \
              <<<"$1" 2>/dev/null)" || return 1
  case "$bugfix" in
    true)  echo fix-bug ;;
    false) echo produce-bead ;;
    *)     return 1 ;;
  esac
}
