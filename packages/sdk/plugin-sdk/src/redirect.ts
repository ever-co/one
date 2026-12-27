import { useLocation, useNavigate } from "@solidjs/router";
import { onMount } from "solid-js";

/**
 * A route that sends an old address to its page, keeping the query and hash (rule R11: the stable
 * URL shapes keep working). Replaces the history entry, so Back does not bounce.
 */
export function redirectTo(target: string) {
  return function Redirect() {
    const navigate = useNavigate();
    const location = useLocation();
    onMount(() => navigate(`${target}${location.search}${location.hash}`, { replace: true }));
    return null;
  };
}
