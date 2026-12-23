import { useCallback, useRef, useState } from "react";
import { apiFetch } from "../../utils/api";
import {useToast} from "../notification/useToast.js";
import {useTranslation} from "../i18n/useTranslation.js";
import { apiAddress } from "../../utils/address.js";
import { useNameRefusal } from "../notification/useNameRefusal.js";

const NOTHING = { type: undefined, list: [] };

const queriedType = (query) => Object.entries(query ?? {})
    .filter(([key]) => key.toLowerCase() === "entity")
    .at(-1)?.[1];

export function useEntities() {
    const { show } = useToast();
    const { t } = useTranslation();
    const refused = useNameRefusal();
    const [result, setResult] = useState(NOTHING);
    const latest = useRef(0);
    const [loading, setLoading] = useState(true);
    const [error, setError] = useState(null);

    const loadAll = useCallback((query) => {
        const request = ++latest.current;
        const isLatest = () => request === latest.current;
        const type = queriedType(query);
        setLoading(true);
        setError(null);
        setResult(NOTHING);

        apiFetch(`/api/query`, { method: "POST", json: query })
            .then((list) => isLatest() && setResult({ type, list }))
            .catch((err) => isLatest() && setError(err))
            .finally(() => isLatest() && setLoading(false));
    }, []);

    const dropEntity = useCallback(async (entity, entityId) => {
        setLoading(entityId);
        setError(null);

        try {
            await apiFetch(apiAddress(entity, entityId), { method: "DELETE" });
            show("success", t("browse.deleted", { id: entityId }));
        } catch (err) {
            if (!refused(err)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("browse.deleteFailed", { id: entityId }));
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    return { list: result.list, listType: result.type, loading, error, loadAll, dropEntity };
}