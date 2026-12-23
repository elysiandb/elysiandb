import { useCallback, useState } from "react";
import { apiFetch } from "../../utils/api";
import {useToast} from "../notification/useToast.js";
import {useTranslation} from "../i18n/useTranslation.js";
import { apiAddress } from "../../utils/address.js";
import { useNameRefusal } from "../notification/useNameRefusal.js";

export function useEntityTypeActions() {
    const { show } = useToast();
    const { t } = useTranslation();
    const refused = useNameRefusal();
    const [loading, setLoading] = useState(null);
    const [error, setError] = useState(null);

    const createEntityType = useCallback(async (entityId) => {
        setLoading(entityId);
        setError(null);

        try {
            await apiFetch(apiAddress(entityId, "create"), {
                method: "POST",
                json: { fields: {} },
            });
            show("success", t("schema.created", { entity: entityId }));
        } catch (err) {
            if (!refused(err)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("schema.createFailed", { entity: entityId }));
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    const dropEntityType = useCallback(async (entityId) => {
        setLoading(entityId);
        setError(null);

        try {
            await apiFetch(apiAddress(entityId), { method: "DELETE" });
            show("success", t("schema.dropped", { entity: entityId }));
        } catch (err) {
            if (!refused(err)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("schema.dropFailed", { entity: entityId }));
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    const updateEntitySchema = useCallback(async (entityId, schema) => {
        setLoading(entityId);
        setError(null);

        try {
            await apiFetch(apiAddress(entityId, "schema"), {
                method: "PUT",
                json: { fields: schema }
            });
            show("success", t("schema.updated", { entity: entityId }));
        } catch (err) {
            if (!refused(err)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("schema.updateFailed", { entity: entityId }));
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    return { dropEntityType, updateEntitySchema, createEntityType, loading, error };
}
