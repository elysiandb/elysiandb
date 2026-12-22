import {useCallback, useRef, useState} from "react";
import {apiFetch} from "../../utils/api";
import { apiAddress } from "../../utils/address.js";
import { useNameRefusal } from "../notification/useNameRefusal.js";

export function useEntityTypes() {
    const [list, setList] = useState([]);
    const [entityTypeData, setEntityTypeData] = useState(null);
    const [loading, setLoading] = useState(true);
    const [error, setError] = useState(null);
    const refused = useNameRefusal();
    const latestOne = useRef(0);

    const loadAll = useCallback(() => {
        setLoading(true);

        apiFetch("/api/entity/types")
            .then((response) => {
                setList(response);
                setLoading(false);
            })
            .catch((err) => {
                setError(err);
                setLoading(false);
            });
    }, []);

    const loadAllNames = useCallback(() => {
        setLoading(true);

        apiFetch("/api/entity/types/name")
            .then((response) => {
                setList(response);
                setLoading(false);
            })
            .catch((err) => {
                setError(err);
                setLoading(false);
            });
    }, []);

    const loadOne = useCallback(async (entityType) => {
        const request = ++latestOne.current;
        setLoading(true);

        try {
            const response = await apiFetch(apiAddress(entityType, "schema"));
            if (request === latestOne.current) {
                setEntityTypeData(response);
            }
        } catch (err) {
            if (request !== latestOne.current) {
                return;
            }
            refused(err);
            setError(err);
        } finally {
            if (request === latestOne.current) {
                setLoading(false);
            }
        }
    }, [refused]);

    return { list, loading, error, loadAll, loadAllNames, loadOne, entityTypeData };
}
