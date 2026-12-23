import { useCallback, useState } from "react";
import { apiFetch } from "../../utils/api";
import { aclAddress } from "../../utils/address.js";
import { useAccountRefusal } from "../notification/useAccountRefusal.js";
import { useToast } from "../notification/useToast.js";
import { useLanguageStore } from "../../i18n/store.js";
import { translate } from "../../i18n/translate.js";

export function useACL() {
    const { show } = useToast();
    const refused = useAccountRefusal();
    const [list, setList] = useState([]);
    const [loading, setLoading] = useState(true);
    const [error, setError] = useState(null);

    const loadAll = useCallback(async (username) => {
        setLoading(true);

        try {
            setList(await apiFetch(aclAddress(username)));
        } catch (err) {
            setError(err);
            if (!refused(err, username)) {
                show("error", translate(useLanguageStore.getState().language, "acl.loadFailed", { username }));
            }
        } finally {
            setLoading(false);
        }
    }, [show, refused]);

    const updateACL = useCallback(async (entity, username, permissions) => {
        await apiFetch(aclAddress(username, entity), {
            method: "PUT",
            json: { permissions }
        });
    }, []);

    const restoreACL = useCallback(async (entity, username) => {
        await apiFetch(aclAddress(username, entity, "default"), {
            method: "PUT",
        });
    }, []);

    return { list, loading, error, loadAll, updateACL, restoreACL };
}
