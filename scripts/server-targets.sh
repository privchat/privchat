# Shared by release builds and Phase 3 acceptance. Caller declares args and expected.
server_targets() {
  local role
  case "${1:-}" in
    monolith) expected=(privchat); args=(-p privchat --bin privchat) ;;
    split)
      expected=()
      args=(--features privchat-logic/directory-link)
      for role in gate msg logic file; do
        expected+=("privchat-$role")
        args+=(-p "privchat-$role" --bin "privchat-$role")
      done ;;
    *) echo "usage: $0 monolith|split" >&2; return 2 ;;
  esac
}
