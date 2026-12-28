#!/usr/bin/env node
"use strict";

const { main } = require("../lib/launcher");

main().then(
  (code) => {
    process.exitCode = code;
  },
  (error) => {
    process.stderr.write(`spellotron: ${error && error.message ? error.message : error}\n`);
    process.exitCode = 1;
  },
);
