import { mount } from "svelte";
import "uplot/dist/uPlot.min.css";

import App from "./App.svelte";
import "./app.css";

mount(App, { target: document.getElementById("app")! });
