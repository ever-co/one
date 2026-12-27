// Imported after `./stub` and before anything that loads the session: the session's read of
// `/v1/auth/me` never answers, so a page runs as it does before the session has loaded.
import { routes } from "./stub";

routes.set("GET /v1/auth/me", new Promise(() => {}));
