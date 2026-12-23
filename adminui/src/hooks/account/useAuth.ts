import { useCallback } from "react";
import { useAccountStore } from "../../account/store";
import { apiFetch } from "../../utils/api";
import { Account } from "../../account/Account";

const LOGOUT_NOT_SAVED_STATUSES = [500, 503, 507];

export enum AuthStatus {
    Unknown,
    Authenticated,
    Guest,
}

export function useAuth() {
    const { account, setAccount, setLogoutNotSaved } = useAccountStore();
    let status;
    switch (account) {
        case null:
            status = AuthStatus.Guest;
            break;
        case undefined:
            status = AuthStatus.Unknown;
            break;
        default:
            status = AuthStatus.Authenticated;
            break;
    }

    const authenticate = useCallback(() => {
        apiFetch<Account>("/api/security/me")
            .then(setAccount)
            .catch(() => setAccount(null));
    }, []);

    const login = useCallback((username: string, password: string) => {
        apiFetch<Account>("/api/security/login", { method: "POST", json: { username, password } })
            .then((account) => {
                setLogoutNotSaved(false);
                setAccount(account);
            })
            .catch(() => setAccount(null));
    }, []);

    const logout = useCallback(() => {
        apiFetch("/api/security/logout", { method: "POST" })
            .then(() => setLogoutNotSaved(false))
            .catch((error) => setLogoutNotSaved(LOGOUT_NOT_SAVED_STATUSES.includes(error?.status)))
            .finally(() => setAccount(null));
    }, []);

    return {
        account,
        status,
        authenticate,
        login,
        logout,
    };
}
