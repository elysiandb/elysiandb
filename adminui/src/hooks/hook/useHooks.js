import {useCallback, useRef, useState} from "react";
import {apiFetch} from "../../utils/api";
import {useToast} from "../notification/useToast.js";
import {useTranslation} from "../i18n/useTranslation.js";
import { apiAddress } from "../../utils/address.js";
import { useNameRefusal } from "../notification/useNameRefusal.js";

export function useHooks() {
    const { show } = useToast();
    const { t } = useTranslation();
    const refused = useNameRefusal();
    const latestList = useRef(0);
    const latestHook = useRef(0);
    const [list, setList] = useState([]);
    const [hook, setHook] = useState(null);
    const [loading, setLoading] = useState(true);
    const [error, setError] = useState(null);

    const loadAllForEntity = useCallback(async (entity) => {
        const request = ++latestList.current;
        setLoading(true);

        try {
            const response = await apiFetch(apiAddress("hook", entity));
            if (request === latestList.current) {
                setList(response);
            }
        } catch (err) {
            if (request !== latestList.current) {
                return;
            }
            if (refused(err)) {
                latestHook.current += 1;
                setList([]);
                setHook(null);
            }
            setError(err);
        } finally {
            if (request === latestList.current) {
                setLoading(false);
            }
        }
    }, [refused]);

    const loadOne = useCallback(async (id) => {
        const request = ++latestHook.current;
        setLoading(true);

        try {
            const response = await apiFetch(apiAddress("hook", "id", id));
            if (request === latestHook.current) {
                setHook(response);
            }
        } catch (err) {
            if (request !== latestHook.current) {
                return;
            }
            if (refused(err)) {
                setHook(null);
            }
            setError(err);
        } finally {
            if (request === latestHook.current) {
                setLoading(false);
            }
        }
    }, [refused]);

    const create = useCallback( async (entity, event, name) => {
        setLoading(true);

        try {
            await apiFetch(apiAddress("hook", entity), {
                method: "POST",
                json: {
                    name,
                    entity,
                    event,
                    priority: 1,
                    script: "",
                    language: "javascript",
                    bypass_acl: true,
                    enabled: false,
                },
            });
            show("success", t("hooks.created", { name, entity }));
        } catch (err) {
            if (!refused(err)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("hooks.createFailed", { entity }));
            }
            throw err;
        } finally {
            setLoading(null);
        }
    }, [show, t, refused]);

    const update = useCallback(async (hook) => {
        setLoading(true);

        try {
            await apiFetch(apiAddress("hook", "id", hook.id), {
                method: "PUT",
                json: hook,
            });
            show("success", t("hooks.saved", { name: hook.name }));
        } catch (err) {
            if (!refused(err)) {
                setError(err?.message ?? t("common.unknownError"));
                show("error", t("hooks.saveFailed"));
            }
            throw err;
        } finally {
            setLoading(false);
        }
    }, [show, t, refused]);

    const refreshSelected = useCallback(async (id, entity) => {
        setLoading(true);
        try {
            const addresses = [apiAddress("hook", entity), apiAddress("hook", "id", id)];
            const [hooks, current] = await Promise.all(addresses.map((address) => apiFetch(address)));
            setList(hooks);
            setHook(current);
        } catch (err) {
            refused(err);
            setError(err);
        } finally {
            setLoading(false);
        }
    }, [refused]);

    return { list, hook, loading, error, loadAllForEntity, loadOne, create, update, refreshSelected };
}
