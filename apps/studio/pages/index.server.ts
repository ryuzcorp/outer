import { defineHead } from "void";

import brand from "../brand.json";

export const head = defineHead(() => ({ title: brand.name }));
