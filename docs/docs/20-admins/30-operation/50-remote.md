---
title: Remote Clusters
---

## Introduction

The following describes how to setup a cluster to be able to run Renku sessions, and connect it to a Renku web portal.
For example, using this feature one can launch session from renkulab.io (local cluster) but make them
run on a different Kubernetes cluster (remote cluster A) compared to where all other sessions run.

```mermaid
flowchart LR
    subgraph Remote K8s cluster A
        AmaltheaRemoteA[Amalthea operator]
        APIA[K8s API]
        SessionA([Remote user session 1])
    end
    subgraph Remote K8s cluster B
        AmaltheaRemoteB[Amalthea operator]
        APIB[K8s API]
        SessionB([Remote user session 2])
    end
    subgraph Local K8s cluster
        Full@{ shape: processes, label: "Services from<br>full Renku deployment..." }
        AmaltheaLocal[Amalthea operator]
        Backend
    end

    Backend --> APIA
    APIA --> AmaltheaRemoteA
    AmaltheaRemoteA --> SessionA

    Backend --> APIB
    APIB --> AmaltheaRemoteB
    AmaltheaRemoteB --> SessionB
```

:::info
The remote clusters do not need a full Renku deployment. But just some custom manifests for
RBAC, priority classes, the Amalthea operator and CSI-rClone.
:::

### SSH Access to sessions in remote clusters

If sessions on a remote cluster should be
accessible via SSH, two more connection details needs to be setup:

1. An oauth2 client with a realm role `ssh_proxy` needs to exist in
   Keycloak and configured at the remote proxy.
2. An openssh public keys needs to be exchanged between the local
   cluster and the remote cluster

The diagram below shows how a SSH connection is established on a remote cluster. The SSH connection and related requests are shown in orange and the request to start a session is shown in blue.

```mermaid
flowchart LR
    User([User SSH client])

    subgraph Local K8s cluster
        Full@{ shape: processes, label: "Services from<br>full Renku deployment..." }
        AmaltheaLocal[Amalthea operator]
        Backend
        Keycloak
        SSHLocal[SSH proxy]
    end

    subgraph Remote K8s cluster
        APIR[K8s API]
        AmaltheaRemote[Amalthea operator]
        SSHRemote[SSH proxy]
        SessionR([Remote user session])
    end

    %% Starting a session (links 0-2)
    Backend --> APIR
    APIR --> AmaltheaRemote
    AmaltheaRemote --> SessionR

    %% SSH access (links 3-7)
    User -- ssh --> SSHLocal
    SSHLocal -- ssh --> SSHRemote
    SSHRemote -- ssh --> SessionR
    SSHRemote -. "get token<br>(ssh_proxy role)" .-> Keycloak
    SSHRemote -. "authorize session" .-> Backend

    linkStyle 0,1,2 stroke:#1f77b4
    linkStyle 3,4,5 stroke:#ff7f0e
    linkStyle 6,7 stroke:#ff7f0e,stroke-dasharray:4 4
```

:::info
If you wish to access remote sessions via SSH you should setup the remote cluster
by using the `renku-remote` Helm chart, as described below.
The manual setup for the remote cluster will not support SSH connections.
:::

## Remote cluster configuration

There are some general requirements that the remote cluster should fulfill before
it can be configured and used with Renku:

- Dedicated Kubernetes namespace where session will run.
- Ingress from public Internet
  - load balancer 6443 to 6443 on all cluster nodes (Kubectl API)
  - load balancer 443 to 443 on all worker nodes for HTTPS access to the user session (JupiterLab or Visual Studio Code for example)
  - A valid TLS certificate for HTTPS access to user sesssions. We use CertManager for this.
- Worker nodes need internet access to retrieve code, container images, and data from repositories
- Network policy enforcement.
- CSI-driver with automatic provisioning support.
  The storage class will be used to provide the working directory of the user session containers.
- Node labels and taints to control on which nodes Renku sessions will run.
  User sessions are scheduled on nodes with the label `renku.io/node-purpose: user`

The configuration of the remote cluster is recommended to do via the
provided helm chart.

### Helm

The helm chart `renku-remote` installs the required components and
resources in the remote cluster. Here is a minimal example call:

```bash
helm repo add renku https://swissdatasciencecenter.github.io/helm-charts
helm repo update
```

After you have added the Helm repository, you can simply install the remote Helm chart.

```bash
helm upgrade --install remote-cluster-A renku/renku-remote --namespace "<your-namespace>"
```

This takes care of installing amalthea, csi-rclone and required
resources (network policies, secrets etc).

### SSH {#remote-ssh}

If sessions in that remote cluster should be accessible via SSH, there must be additional settings provided.
This is currently only supported via the Helm chart for the remote cluster.

```
helm upgrade --install renku-remote \
    --namespace "<your-namespace>" \
    --set mainRenkuUrl="https://main.renku.io" \ # url back to "main" renku
    --set sshProxy.enabled=true \ ## optional, if ssh access should be enabled
    --set sshProxy.domain="ssh.<your-domain>" \ # optional, provide a domain name
    --set sshProxy.keycloak.clientSecret="ssh-proxy-keycloak" \ # secret name where the keycloak client secret is placed
    --set sshProxy.keycloak.url="http://keycloak/auth/" # url to keycloak
```

First, with `sshProxy.enabled=true` a ssh proxy component is
installed. The local cluster connects via ssh to the ssh-proxy at the
remote cluster. This requires to exchange openssh public keys of each
side and, the local cluster must have the ssh-proxy enabled as well.
After installing the remote cluster via that helm chart, you can
retrieve the public key of the remote cluster:

```
kubectl -n <your-namespace> get secret renku-remote-ssh-proxy \
  -o jsonpath='{.data.openSshHostKey}' | \
  base64 -d | ssh-keygen -y -f /dev/stdin | tee /tmp/hostkey-R.pub
```

This public key must be provided when registering the remote cluster at
the local cluster as [described below](#save-the-configuration-via-the-api).

Second, the ssh-proxy at the remote cluster needs to call into the
local cluster for authorizing ssh sessions. These calls are protected
by tokens obtained from keycloak. It is required to setup an oauth
client that has a realm role `ssh_proxy`. Then provide the necessary
details (keycloak url, client secret) to the above helm command
installing the remote cluster. The `sshProxy.keycloak.clientSecret` is
a k8s secret name whose key `sshProxyClientSecret` contains the client
secret as configured in keycloak. Additonally the realm can be
configured via `sshProxy.keycloak.realm`. The client id is currently
fixed to be `ssh-proxy`.

If you use the same keycloak client as the local cluster, you can copy
the secret:

```
kubectl -n "<local-ns>" get secret "renku-ssh-proxy-keycloak" -ojson | \
    jq '{ apiVersion: .apiVersion, data: .data, kind: .kind, type: .type,
        metadata: { name: "ssh-proxy-keycloak" } }' | \
    kubectl -n "<your-remote-ns>" apply -f -
```

The command above gets the secret from the local cluster and simply
copies it into the remote, please adjust as necessary.

### Manual

Installing the remote cluster via the Helm chart is recommended.
The following section describes how to install the components manually
if you do not wish to use Helm. Note that this method of setting up the
remote cluster cannot support SSH access to sessions.

#### Network policy

Egress setup: Allow traffic to the main cluster and Internet, while preventing access to any cluster services.

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: egress-from-renku-v2-sessions
spec:
  egress:
    - to:
        # DNS resolution
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: kube-system
          podSelector:
            matchLabels:
              k8s-app: kube-dns
      ports:
        - port: 53
          protocol: UDP
        - port: 53
          protocol: TCP
    - to:
        # Allow access to any port/protocol as long as it is directed
        # outside of the cluster. This is done by excluding
        # IP ranges which are reserved for private networking from
        # the allowed range.
        - ipBlock:
            cidr: 0.0.0.0/0
            except:
              - 10.0.0.0/8
              - 172.16.0.0/12
              - 192.168.0.0/16
  podSelector:
    matchLabels:
      app.kubernetes.io/created-by: controller-manager
      app.kubernetes.io/name: AmaltheaSession
  policyTypes:
    - Egress
```

#### Priority classes

Renku uses priority classes to enforce resource quotas for sessions.
You should create the priority classes on the remote cluster manually
for each resource pool that points to a remote cluster and has a quota.

```yaml
apiVersion: scheduling.k8s.io/v1
description: Used to enfore resource quotas for Renku
kind: PriorityClass
metadata:
  name: renku-resource-pool-1-priority-class
preemptionPolicy: Never
value: 100
```

#### Authentication

The local cluster needs to authenticate with the remote. Currently this is possible
by generating a kubeconfig for the remote cluster that the backend service from
local cluster will use to access the Kubernetes API. You can generate the credentials
for this authentication by creating a `Role`, `RoleBinding` and a `ServiceAccount` on
the remote cluster.

The exact values for the role can be extracted from the Renku Helm chart
which defines the Role and permissions for the `data-service` in order to
use the local cluster. The same permissions are needed on the remote cluster.

```yaml
apiVersion: v1
kind: ServiceAccount
metadata:
  name: cross-cluster-sa
---
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: cross-cluster-role
rules:
  - apiGroups: [""]
    resources: ["pods", "pods/log", "services", "endpoints", "secrets"]
    verbs: ["get", "list", "watch"]
  - apiGroups: [""]
    resources: ["pods", "secrets"]
    verbs: ["delete"]
  - apiGroups: ["apps"]
    resources: ["statefulsets"]
    verbs: ["get", "list", "watch", "patch"]
  - apiGroups: [""]
    resources: ["secrets"]
    verbs: ["create", "update", "delete", "patch"]
  - apiGroups: ["amalthea.dev"]
    resources: ["amaltheasessions"]
    verbs: ["create", "update", "delete", "patch", "list", "get", "watch"]
  - apiGroups: [""]
    resources: ["resourcequotas"]
    verbs: ["create", "update", "delete", "patch", "list", "get", "watch"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata:
  name: cross-cluster-rolebinding
subjects:
  - kind: ServiceAccount
    name: cross-cluster-sa
    namespace: <change to the namespace where the sessions will run>
roleRef:
  kind: Role
  name: cross-cluster-role
  apiGroup: rbac.authorization.k8s.io
```

:::note
Remember to change the namespace in the Rolebinding `subjects` section of the manifest above.
:::

You also need to create secret that will hold the credentials for the Kubernetes API.
Older versions of Kubernetes may create this automatically so check before you create the secret below.

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: cross-cluster-sa-secret
  annotations:
    kubernetes.io/service-account.name: cross-cluster-sa
type: kubernetes.io/service-account-token
```

After you create the secret you should see that it has been populated with values
in the `namespace`, `ca.crt` and `token` keys.
Kubernetes does this automatically due to the `kubernetes.io/service-account.name` annotation.
Here is an example of the fields that Kubernetes will add to the secret:

```yaml
apiVersion: v1
kind: Secret
metadata:
  name: cross-cluster-sa-secret
  annotations:
    kubernetes.io/service-account.name: cross-cluster-sa
data:
  ca.crt: xxxxx
  namespace: xxxxxx
  token: xxxxx
type: kubernetes.io/service-account-token
```

#### Deploy the User Session Operator (AmaltheaSession)

- Retrieve the helm chart repository:

  ```bash
  helm repo add renku https://swissdatasciencecenter.github.io/helm-charts
  helm repo update
  ```

- User session operator in the `renku-user-sessions` dedicated namespace, with the default priority class and remote service account:

  ```bash
  helm install \
    --generate-name \
    --create-namespace \
    --namespace renku-user-sessions \
    renku/amalthea-sessions
  ```

:::note
The versions of the Amalthea operator between the local and remote clusters must be identical.
Please reach out to the local cluster administrator to check which version you should use.
:::

#### Deploy CSI-rClone

CSI-rClone has to run on every node on the remote cluster where sessions may run.
Therefore you need to make sure you add the correct tolerations in the values file for the
Helm chart for any taints you may add on nodes intended for user sessions.

```bash
helm install \
--create-namespace \
--namespace csi-rclone \
csi-rclone \
renku/csi-rclone
```

:::note
The versions of the CSI-rClone between the local and remote clusters must be identical.
Please reach out to the local cluster administrator to check which version you should use.
:::

### Kubeconfig for the remote cluster

Whether you used the Helm chart or the manual installation you will have to extract
values from the remote cluster and combine them into a Kubeconfig that will be then used
by the local cluster to launch sessions in the remote cluster.

```yaml
apiVersion: v1
kind: Config
clusters:
  - cluster:
      certificate-authority-data: <extract from ca.crt key from the secret above, no need to base64 decode>
      server: <hostname to the remote cluster Kubernetes API>
    name: remote-cluster-A
contexts:
  - context:
      cluster: remote-cluster-A
      namespace: <extract from namespace key from the secret above>
      user: remote-cluster-A
    name: remote-cluster-A
users:
  - name: remote-cluster-A
    user:
      token: <extract from token key from the secret above>
current-context: remote-cluster-A
```

:::note
Remember to base64 decode the namespace and token when you extract them from the secret and save them
in the kubeconfig. The CA certificate does not have to be base64 decoded because the kubeconfig
requires it in base64 encoded form.
:::

Once you have put together the whole kubeconfig, it is a good idea to test this with your local `kubectl` tool.
You should be able to at least list pods in the namespace of the remote cluster.

```bash
KUBECONFIG=<path to kubeconfig.yml> kubectl -n <namespace> get pods
```

## Local cluster configuration

### Kubeconfig secret

In the previous section we described how to derive the `kubeconfig` for a remote cluster.
That kubeconfig now needs to be added into a dedicated secret in the "local" cluster
where the backed services will be able to read it and connect to the remote cluster.

The name of the secret with all the remote cluster `kubeconfig`s can be found in the Helm chart
values file at `.dataService.remoteClustersKubeconfigSecretName`.
If you do not have this value specified in your Helm chart (by default it is blank).
Then, you should set the value and upgrade your Helm installation.

Here is an example of the `kubeconfig`s secret, assuming the full Renku deployment
runs under the `renku` namespace:

```yaml
kind: Secret
apiVersion: v1
metadata:
  name: "remote-cluster-secrets"
  namespace: "renku"
stringData:
  remote-cluster.yaml: |
    apiVersion: v1
    kind: Config
    clusters:
      - cluster:
          certificate-authority-data: <extract from ca.crt key from the secret above, no need to base64 decode>
          server: <hostname to the remote cluster Kubernetes API>
        name: remote-cluster-A
    contexts:
      - context:
          cluster: remote-cluster-A
          namespace: <extract from namespace key from the secret above>
          user: remote-cluster-A
        name: remote-cluster-A
    users:
      - name: remote-cluster-A
        user:
          token: <extract from token key from the secret above>
```

:::note
The key of the Kubernetes secret should match the `config_name` field in the payload
for registering the cluster with the API.
:::

With the [above script creating the remote cluster
config](#create-remote-cluster-config), the following uses it to
construct the secret to apply to the local cluster.

_setup-remote-cluster.sh_:

```
#/usr/bin/env bash
local_ns="<renku-local-ns>"
secret_name="remote-cluster-secrets"
secret_key="remote-cluster.yaml"

jq -n --arg cfg "$(./create-remote-cluster-config.sh)" --arg ns "$local_ns" \
          --arg cfgname "$secret_name" \
          --arg seckey "$secret_key" \
   '{kind: "Secret", apiVersion: "v1",
     metadata: {name: $cfgname, namespace: $ns},
     stringData: {$seckey: $cfg}}' | yq -p=json -o=yaml -P -
```

After setting up both scripts:

```
./setup-remote-cluster.sh | kubectl -n "<renku-local-ns>" apply -f -
```

:::note
When using the scripts, you need to adjust them to fit your
needs. Especially, the `kubectl` command is once acting on the
renku-local cluster and then on the remote cluster. These calls need
to be inspected and adjusted.
:::

### Save the configuration via the API

The first step is to define the remote cluster parameters, which are stored using the `/clusters` API endpoint.
Below is an example payload, assuming `remote-cluster.yaml` is the key of the secret that contains all `Kubeconfig`s
for the remote clusters. The name of the secret that contains all remote `Kubeconfig`s can be defined at
`.dataService.remoteClustersKubeconfigSecretName` in the Helm chart values.

Adapt the example below as required.

```json
{
  "name": "Remote Cluster",
  "config_name": "remote-cluster.yaml",
  "session_protocol": "https",
  "session_host": "sessions.example.org",
  "session_port": 443,
  "session_path": "/sessions",
  "session_ingress_class_name": "renku-user-session-ingress-class",
  "session_ingress_annotations": {},
  "session_storage_class": "renku-user-session-storage-class",
  "session_tls_secret_name": "",
  "session_ingress_use_default_cluster_tls_cert": true
}
```

:::note
When using `"session_ingress_use_default_cluster_tls_cert": true`,
_you have to set_ `"session_tls_secret_name": ""` as well, otherwise the API call will fail.
:::

:::note
If creating the resource pool fails with a message like `Could not find cluster with id XXXXXX in the list of clusters`. This means that you either got the cluster ID wrong or you need to restart the `data_service`, `k8s_watcher` and `data_tasks` services after you have added a new kubeconfig to the kubeconfigs secret.
:::

#### SSH access {#local-ssh}

When the remote cluster is used for sessions with ssh access, the ssh
link between main renku and the remote cluster that handles the
sessions must be established. In the [previous step](#remote-ssh) we
created the openssh public key of the remote cluster (stored at
`/tmp/hostkey-R.pub`). This as well as other connection details need
to be provided with the registration request.

```json
{
  "name": "Remote Cluster",
  ...
  "ssh_settings": {
    "target_host": "10.0.0.2",
    "target_port": 22,
    "username": "renku",
    "public_host_key": "<remote_host_key_pub>"
  }
}
```

The `ssh_settings` is an optional key and if defined, will tell renku
how to connect via SSH to the remote cluster.

Once you registered the remote cluster with that request, the response
from the API contains the public key from the local cluster.
This key must be supplied back to the remote cluster, to complete the key exchange.
After that both public keys are known to each other and the SSH proxy from the local
cluster can connect to the SSH proxy in the remote cluster.
Run Helm against the remote cluster with the public key you received in the API
response from the `POST` request at the `/clusters` endpoint:

```
helm upgrade <release-name> renku/renku-remote \
  --namespace <remote-cluster-namespace> \
  --reuse-values \
  --set sshProxy.authorizedKey="<auth_public_key from main-renku>"
```

If you haven't stored the public key from the response, you can obtain it
from the stored private key:

```
kubectl -n $local_ns get secrets renku-ssh-identities -o json | \
  jq -r '.data."CLUSTER_ID_FROM_API"|@base64d' | \
  ssh-keygen -yf /dev/stdin
```

You need to replace `CLUSTER_ID_FROM_API` with the actual
cluster ID of your remote cluster. Just use the API to send a GET request
at the `/clusters` endpoint to list all remote clusters and to obtain the
ID for the correct cluster.

### Security considerations

Renku sessions are embedded in an iframe. And when you run the session on a remote cluster
then the session hostname is different from the website hostname that hosts the iframe.
So to make this work we need to set the `SameSite` property on the session cookie to `none`.

This raises additional security concerns that should be mitigated as follows on the
remote cluster ingress configuration.

:::note
It may acceptable to just always open remote sessions in Renku via a separate tab.
If this is the case then do not set the `SameSite` property to `none` and you do not have
to implement the additional mitigations discussed below.
:::

1. Enable Cross-Origin Resource Sharing (CORS)

```yaml
nginx.ingress.kubernetes.io/enable-cors: "true"
nginx.ingress.kubernetes.io/cors-allow-origin: "https://<remote hostname>"
nginx.ingress.kubernetes.io/cors-allow-credentials: "true"
nginx.ingress.kubernetes.io/cors-allow-methods: "GET, PUT, POST, DELETE, PATCH, OPTIONS"
nginx.ingress.kubernetes.io/cors-allow-headers: "$http_access_control_request_headers"
```

:::info
You should add the `--skip-auth-preflight=true` to oauth2proxy in the session.
This can be done via Helm chart values on the amalthea-sessions Helm chart.
:::

2. Specify a Content Security Policy (CSP)

This says what hosts can embed the session in an iframe. If you are using nginx ingress
as the ingress controller, you can set this via the following ingress annotation:

```yaml
nginx.ingress.kubernetes.io/configuration-snippet: |
  more_set_headers "Content-Security-Policy: frame-ancestors 'self' <remote hostname>";
```

With all of these ingress headers, the payload to create the cluster configuration via the API
would look something like this:

```yaml
{
  "name": "Remote Cluster",
  "config_name": "remote-cluster.yaml",
  "session_protocol": "https",
  "session_host": "sessions.example.org",
  "session_port": 443,
  "session_path": "/sessions",
  "session_ingress_class_name": "renku-user-session-ingress-class",
  "session_ingress_annotations":
    {
      "nginx.ingress.kubernetes.io/enable-cors": "true",
      "nginx.ingress.kubernetes.io/cors-allow-origin": "https://<local hostname>",
      "nginx.ingress.kubernetes.io/cors-allow-credentials": "true",
      "nginx.ingress.kubernetes.io/cors-allow-methods": "GET, PUT, POST, DELETE, PATCH, OPTIONS",
      "nginx.ingress.kubernetes.io/cors-allow-headers": '"$http_access_control_request_headers"',
      "nginx.ingress.kubernetes.io/configuration-snippet": "more_set_headers \"Content-Security-Policy: frame-ancestors 'self' https://<local hostname>\";\n",
    },
  "session_storage_class": "renku-user-session-storage-class",
  "session_tls_secret_name": "",
  "session_ingress_use_default_cluster_tls_cert": true,
}
```

:::warning
Removing or not setting the CORS and CSP headers above can have serious security implications.
If you are using a different controller make sure you set all equivalent annotations.
:::

### Create a resource pool for the remote cluster

Once the cluster connection has been defined, you can use the GET operation to retrieve the cluster connection descriptor, and from there retrieve the associated ULID and create a resource pool which is linked to it.

The following parameters are defined by the remote cluster administrator, with the example values used below:

- quota.id: `renku-resource-pool-1-priority-class`, which is the priority class name to use.

Quota parameters & classes should also be discussed with / provided by the remote cluster administrators as well, so that it matches the resources of the remote cluster.

Again, adapt the following example resource pool description as needed:

```json
{
  "quota": {
    "cpu": 5,
    "memory": 250,
    "gpu": 0,
    "id": "renku-resource-pool-1-priority-class"
  },
  "public": false,
  "default": false,
  "classes": [
    {
      "name": "remote-default",
      "cpu": 0.1,
      "memory": 1,
      "gpu": 0,
      "max_storage": 4,
      "default_storage": 1,
      "default": true
    },
    {
      "name": "remote-small",
      "cpu": 0.1,
      "memory": 1,
      "gpu": 0,
      "max_storage": 4,
      "default_storage": 1,
      "default": false
    },
    {
      "name": "remote-medium",
      "cpu": 0.5,
      "memory": 2,
      "gpu": 0,
      "max_storage": 4,
      "default_storage": 1,
      "default": false
    }
  ],
  "cluster_id": "${REMOTE_CLUSTER_ULID}",
  "name": "Remote Cluster"
}
```

:::note
If creating the resource pool fails with a message like `Could not find cluster with id XXXXXX in the list of clusters`. This means that you either got the cluster ID wrong or you need to restart the `data_service`, `k8s_watcher` and `data_tasks` services after you have added a new kubeconfig to the kubeconfigs secret.
:::

### Update Keycloak configuration

Adapt the Keycloak callback URL in the `renku-jupyterserver` client in the keycloack admin panel of the Renku realm by adding the base url of the external cluster, in both `Valid redirect URLs` and `Web origins`. This should look like:

```
https://www.example.org/*
```

### Restart the backend services

The `renku-data-service`, `renku-k8s-watcher`, and `renku-secrets-storage` pods need to be
restarted in order to use the new configuration.

As a check, you may watch the logs as each service will announce all the kubeconfigs being loaded as they restart, or during their first remote connections.
