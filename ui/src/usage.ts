import { mount } from "svelte";
import "uplot/dist/uPlot.min.css";

import "./app.css";
import UsagePage from "./UsagePage.svelte";

mount(UsagePage, { target: document.getElementById("app")! });
