import { useCallback } from "react";
import { useToast } from "./useToast.js";
import { useLanguageStore } from "../../i18n/store.js";
import { translate } from "../../i18n/translate.js";
import { UnmanageableNameError } from "../../utils/address.js";

export function useNameRefusal() {
    const { show } = useToast();

    return useCallback((error) => {
        if (!(error instanceof UnmanageableNameError)) {
            return false;
        }

        show("error", translate(useLanguageStore.getState().language, "common.unmanageableName"), 8000);
        return true;
    }, [show]);
}
