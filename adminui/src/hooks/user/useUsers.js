import {useCallback, useState} from "react";
import {apiFetch} from "../../utils/api";
import {useToast} from "../notification/useToast.js";
import {useTranslation} from "../i18n/useTranslation.js";
import {userAddress} from "../../utils/address.js";
import {useAccountRefusal} from "../notification/useAccountRefusal.js";

export function useUsers() {
    const { show } = useToast();
    const { t } = useTranslation();
    const refused = useAccountRefusal();
    const [list, setList] = useState([]);
    const [loading, setLoading] = useState(true);
    const [error, setError] = useState(null);

    const loadAll = useCallback(() => {
        setLoading(true);

        apiFetch("/api/security/user")
            .then((response) => {
                setList(response.users);
                setLoading(false);
            })
            .catch((err) => {
                setError(err);
                setLoading(false);
                if (err?.data?.error) {
                    show("error", String(err.data.error), 15000);
                }
            });
    }, [show]);

    const createUser = useCallback(async (user) => {
        setLoading(true);

        try {
            await apiFetch(`/api/security/user`, {
                method: "POST",
                json: user,
            });
            show("success", t("users.created"));
        } catch (err) {
            setError(err?.message ?? t("common.unknownError"));
            show("error", t("users.createFailed"));
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t]);

    const changeUserPassword = useCallback(async (username, password) => {
        setLoading(true);

        try {
            await apiFetch(userAddress(username, "password"), {
                method: "PUT",
                json: {password: password},
            });
            show("success", t("users.passwordChanged"));
        } catch (err) {
            if (!refused(err, username)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("users.passwordChangeFailed"));
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    const changeUserRole = useCallback(async (username, role) => {
        setLoading(true);

        try {
            await apiFetch(userAddress(username, "role"), {
                method: "PUT",
                json: {role: role},
            });
            show("success", t("users.roleChanged"));
        } catch (err) {
            if (!refused(err, username)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("users.roleChangeFailed"));
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    const deleteUser = useCallback(async (username, password) => {
        setLoading(true);

        try {
            await apiFetch(userAddress(username), {
                method: "DELETE",
                json: {password: password},
            });
            show("success", t("users.deleted"));
        } catch (err) {
            if (!refused(err, username)) {
                setError(err?.message ?? t("common.unknownError"));
                const reason = err?.status === 503 ? err.data?.error : null;
                show("error", t("users.deleteFailed"), reason ? 15000 : undefined);
                if (reason) {
                    show("error", String(reason), 15000);
                }
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    return { list, loading, error, loadAll, deleteUser, createUser, changeUserPassword, changeUserRole };
}
