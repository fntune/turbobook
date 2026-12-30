FROM python:3.12.12-slim

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    MPLBACKEND=Agg

RUN python -m pip install --no-cache-dir \
    numpy==2.6.0 \
    pandas==3.1.2 \
    polars==2.2.0 \
    pyarrow==27.0.0 \
    matplotlib==3.11.2 \
    duckdb==2.0.1 \
    pillow==13.0.0

USER 65534:65534
