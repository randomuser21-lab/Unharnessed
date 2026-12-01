# Bench v3 image: the agent's dev binary is mounted at /opt/unharnessed
# (read-only), the task at /work, and the session artifacts at /out.
# The harness config (providers, model catalog) and a kernel venv with
# unharnessed-runtime are baked in, so the container resolves the same
# models and boots the REPL without provisioning.
FROM python:3.12-slim

RUN pip install --no-cache-dir pytest==8.3.4

# The kernel interpreter: the runtime shim plus the default REPL packages.
# `UNHARNESSED_KERNEL_PYTHON` points the agent at it, so no `uv` bootstrap.
COPY runtime/ /opt/unharnessed-runtime
RUN python -m venv /opt/kernel \
    && /opt/kernel/bin/pip install --no-cache-dir /opt/unharnessed-runtime \
    && /opt/kernel/bin/pip install --no-cache-dir ipython pytest \
        requests httpx pyyaml tomli python-dotenv beautifulsoup4 pydantic tyro

# The runner mounts the binary; this is only a default so a bare
# `docker run` still has something to exec.
ENV UNHARNESSED_BIN=/opt/unharnessed/unharnessed
ENV UNHARNESSED_LOG=/out/harness.jsonl
ENV UNHARNESSED_CODING_AGENT_DIR=/root/.unharnessed
ENV UNHARNESSED_KERNEL_PYTHON=/opt/kernel/bin/python

WORKDIR /work
ENTRYPOINT ["/bin/bash", "-lc"]

# The harness configuration (providers, model catalog) baked in.
COPY config/ /root/.unharnessed/