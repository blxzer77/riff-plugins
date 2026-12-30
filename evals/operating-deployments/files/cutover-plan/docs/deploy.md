# Orders API Deployment Guide (last updated 2025-11)

- Production runs `orders-api:v2.2.0` on port `8080`.
- Storage bucket: `s3://orders-prod-assets`.
- Rollback: redeploy `orders-api:v2.2.0` from the container registry.
- Stop `billing-worker` directly before deploying `orders-api`.
