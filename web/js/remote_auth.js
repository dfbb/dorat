import { t as defaultT } from "./i18n.js";
import { resolveBootstrapRequest } from "./window_view.js";

export function createRemoteAuthController({
    dom,
    state,
    t = defaultT,
    getBootstrap,
    dispatchEffects,
    onLoginSucceeded,
    onLoggedOut,
}) {
    function clearBootstrapCredentials() {
        const boot = getBootstrap();
        if (!boot) {
            return;
        }
        if (typeof boot.clearCredentials === "function") {
            boot.clearCredentials();
        } else if (typeof boot.setSessionToken === "function") {
            boot.setSessionToken(null);
        }
    }

    async function readErrorDetails(resp, fallback) {
        let message = fallback;
        let retryAfter = null;
        const retryHeader = resp.headers?.get("Retry-After");
        if (retryHeader && /^\d+$/.test(retryHeader.trim())) {
            retryAfter = Number(retryHeader.trim());
        }
        try {
            const json = await resp.json();
            if (json) {
                if (typeof json.error === "string" && json.error) {
                    message = json.error;
                } else if (typeof json.message === "string" && json.message) {
                    message = json.message;
                }
                if (typeof json.retry_after_secs === "number") {
                    retryAfter = json.retry_after_secs;
                }
            }
        } catch {
            // Non-JSON response body.
        }
        const err = new Error(message);
        err.status = resp.status;
        err.retryAfter = retryAfter;
        return err;
    }

    async function fetchRemoteStatus() {
        const req = resolveBootstrapRequest(
            "/_remote/status",
            { method: "GET", cache: "no-store" },
            getBootstrap(),
            {
                apiBaseOverride: state.bootstrapApiBase,
                tokenOverride: state.bootstrapSessionToken,
            },
        );
        const resp = await fetch(req.url, req.init);
        if (resp.status === 401) {
            let unauthJson = null;
            try {
                unauthJson = await resp.json();
            } catch {
                unauthJson = null;
            }
            if (unauthJson?.theme) {
                dispatchEffects({ type: "apply_theme", theme: unauthJson.theme });
            }
            return { authenticated: false, status: unauthJson };
        }
        if (!resp.ok) {
            throw await readErrorDetails(
                resp,
                t("login.status_check_failed", { status: resp.status }),
            );
        }
        let json = null;
        try {
            json = await resp.json();
        } catch {
            json = null;
        }
        if (json?.theme) {
            dispatchEffects({ type: "apply_theme", theme: json.theme });
        }
        const authenticated =
            json && typeof json.authenticated === "boolean" ? json.authenticated : true;
        return { authenticated, status: json };
    }

    async function postLogin(password) {
        const boot = getBootstrap();
        const req = resolveBootstrapRequest(
            "/_remote/login",
            {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ password }),
            },
            boot,
            {
                apiBaseOverride: state.bootstrapApiBase,
                tokenOverride: state.bootstrapSessionToken,
                isLogin: true,
            },
        );
        const resp = await fetch(req.url, req.init);
        if (!resp.ok) {
            throw await readErrorDetails(resp, t("login.failed_status", { status: resp.status }));
        }
        let json = null;
        try {
            json = await resp.json();
        } catch {
            json = { ok: true };
        }
        if (boot) {
            if (typeof json?.session_token === "string" && json.session_token.length > 0) {
                dispatchEffects({ type: "bootstrap_token_captured", token: json.session_token });
            }
            if (typeof boot.setPassword === "function") {
                boot.setPassword(password);
            }
        }
        return json || { ok: true };
    }

    async function postLogout() {
        const boot = getBootstrap();
        const req = resolveBootstrapRequest(
            "/_remote/logout",
            { method: "POST" },
            boot,
            {
                apiBaseOverride: state.bootstrapApiBase,
                tokenOverride: state.bootstrapSessionToken,
            },
        );
        const resp = await fetch(req.url, req.init);
        if (boot) {
            clearBootstrapCredentials();
        }
        if (!resp.ok && resp.status !== 401) {
            throw await readErrorDetails(resp, t("login.logout_failed", { status: resp.status }));
        }
    }

    function showLoginView(errorMessage = "") {
        dom.appView.hidden = true;
        dom.loginView.hidden = false;
        if (errorMessage) {
            dom.loginError.textContent = errorMessage;
            dom.loginError.hidden = false;
        } else {
            dom.loginError.textContent = "";
            dom.loginError.hidden = true;
        }
        dom.loginPassword.focus();
    }

    const handleLoginSubmit = async (e) => {
        e.preventDefault();
        const password = dom.loginPassword.value;
        if (!password) {
            return;
        }
        dom.loginSubmit.disabled = true;
        dom.loginError.hidden = true;
        try {
            await postLogin(password);
            onLoginSucceeded();
        } catch (err) {
            let msg = err?.message || t("login.failed");
            if (err?.status === 429 && err.retryAfter) {
                msg = t("login.too_many_attempts", { sec: err.retryAfter });
            } else if (err?.status === 401) {
                msg = t("login.invalid_password");
            }
            dom.loginError.textContent = msg;
            dom.loginError.hidden = false;
            dom.loginPassword.select();
        } finally {
            dom.loginSubmit.disabled = false;
        }
    };

    const handleLogoutClick = async () => {
        try {
            await postLogout();
        } catch {
            // Proceed with local teardown even if logout request failed.
        }
        onLoggedOut();
    };

    dom.loginForm.addEventListener("submit", handleLoginSubmit);
    dom.logoutBtn.addEventListener("click", handleLogoutClick);

    function dispose() {
        dom.loginForm.removeEventListener("submit", handleLoginSubmit);
        dom.logoutBtn.removeEventListener("click", handleLogoutClick);
    }

    return {
        fetchStatus: fetchRemoteStatus,
        login: postLogin,
        logout: postLogout,
        clearBootstrapCredentials,
        showLogin: showLoginView,
        dispose,
    };
}
