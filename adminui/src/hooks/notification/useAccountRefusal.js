import { useCallback } from "react";
import { useToast } from "./useToast.js";
import { useLanguageStore } from "../../i18n/store.js";
import { translate } from "../../i18n/translate.js";
import { spelledOut, UnmanageableNameError } from "../../utils/address.js";

const AMBIGUOUS_NAME = "an account is named exactly ";
const BLANK = /\p{White_Space}/u;

function refusalKey(error, username) {
    if (error instanceof UnmanageableNameError) {
        return BLANK.test(username) ? "users.spacedAccount" : "users.unmanageableAccount";
    }

    if (error?.status === 409 && String(error.data?.error).startsWith(AMBIGUOUS_NAME)) {
        return "users.ambiguousAccount";
    }

    return null;
}

export function useAccountRefusal() {
    const { show } = useToast();

    return useCallback((error, username) => {
        const key = refusalKey(error, username);

        if (!key) {
            return false;
        }

        const account = spelledOut(username);
        show("error", translate(useLanguageStore.getState().language, key, { account }), 15000);
        return true;
    }, [show]);
}
