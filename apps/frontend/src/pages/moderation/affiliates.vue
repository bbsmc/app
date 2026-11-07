<template>
  <div>
    <NewModal ref="editModal" :closable="!saving" :close-on-esc="!saving">
      <template #title>
        <div class="truncate text-lg font-extrabold text-contrast">
          {{ editing ? `编辑合作方 · ${editing.project_name}` : "新增合作方" }}
        </div>
      </template>
      <div class="modal-content affiliate-form">
        <div v-if="!editing" class="form-group">
          <label for="affiliate-project">项目 <span class="required">*</span></label>
          <div class="inline-input">
            <input
              id="affiliate-project"
              v-model="form.project"
              type="text"
              placeholder="项目 slug 或 ID，如 snk"
              autocomplete="off"
              maxlength="64"
            />
            <ButtonStyled>
              <button
                type="button"
                :disabled="!form.project.trim() || checking"
                @click="lookupProject"
              >
                {{ checking ? "查询中..." : "查询项目" }}
              </button>
            </ButtonStyled>
          </div>
          <small v-if="lookedUp" class="hint">
            {{ lookedUp.title }}（/{{ lookedUp.project_type }}/{{ lookedUp.slug }}）
            <template v-if="lookedUp.affiliate">
              ，已绑定「{{ lookedUp.affiliate.name }}」，保存会覆盖
            </template>
          </small>
        </div>

        <div class="form-group">
          <label for="affiliate-name">合作方名称 <span class="required">*</span></label>
          <input id="affiliate-name" v-model="form.name" type="text" maxlength="128" />
        </div>

        <div class="form-group">
          <label for="affiliate-code">优惠码</label>
          <input
            id="affiliate-code"
            v-model="form.code"
            type="text"
            maxlength="64"
            placeholder="留空则 /server 页不显示优惠码"
          />
        </div>

        <div class="form-group">
          <label for="affiliate-link">购买链接 <span class="required">*</span></label>
          <input
            id="affiliate-link"
            v-model="form.link"
            type="text"
            maxlength="2048"
            placeholder="https://item.taobao.com/..."
          />
        </div>
      </div>
      <div class="modal-actions">
        <ButtonStyled color="brand">
          <button :disabled="saving" @click="save">{{ saving ? "保存中..." : "保存" }}</button>
        </ButtonStyled>
        <ButtonStyled>
          <button :disabled="saving" @click="editModal?.hide()">取消</button>
        </ButtonStyled>
      </div>
    </NewModal>

    <ConfirmModal
      ref="removeModal"
      title="移除合作方？"
      :description="`将移除「${active?.project_name ?? ''}」的联机合作方「${active?.name ?? ''}」，资源页广告将回到默认链接。`"
      proceed-label="确认移除"
      @proceed="doRemove"
    />

    <section class="universal-card">
      <div class="header-section">
        <div>
          <h2>联机合作方</h2>
          <p class="description">
            绑定了合作方的资源，其联机服务器广告会带上该资源，/server
            页显示合作方名称与优惠码。也可在资源「设置 → 超级管理员设置」中修改。
          </p>
        </div>
        <ButtonStyled color="brand">
          <button @click="openCreate"><PlusIcon aria-hidden="true" /> 新增合作方</button>
        </ButtonStyled>
      </div>

      <div class="toolbar">
        <input
          v-model="keyword"
          type="search"
          class="search-input"
          placeholder="搜索项目或合作方"
        />
        <span class="count">共 {{ items.length }} 个资源</span>
      </div>

      <div v-if="pending && items.length === 0" class="state-text">加载中...</div>
      <div v-else-if="error" class="state-text">
        加载失败：{{ error.data?.description || error.message }}
        <ButtonStyled><button @click="refresh()">重试</button></ButtonStyled>
      </div>
      <div v-else-if="filtered.length === 0" class="state-text">
        {{ keyword ? "没有匹配的结果" : "还没有绑定合作方的资源，点击右上角「新增合作方」添加。" }}
      </div>
      <ul v-else class="affiliate-list">
        <li v-for="item in filtered" :key="item.project_id" class="affiliate-item">
          <Avatar :src="item.icon_url" :alt="item.project_name" size="2.75rem" />
          <div class="affiliate-info">
            <div class="affiliate-title-row">
              <nuxt-link
                :to="`/project/${item.slug ?? item.project_id}`"
                target="_blank"
                class="affiliate-project"
              >
                {{ item.project_name }}
              </nuxt-link>
              <span class="affiliate-slug">{{ item.slug ?? item.project_id }}</span>
            </div>
            <div class="affiliate-meta">
              <strong>{{ item.name }}</strong>
              <span v-if="item.code" class="affiliate-code">优惠码 {{ item.code }}</span>
              <a
                :href="item.link"
                target="_blank"
                rel="noopener"
                class="affiliate-link"
                :title="item.link"
              >
                <LinkIcon aria-hidden="true" /> {{ item.link }}
              </a>
            </div>
          </div>
          <div class="affiliate-actions">
            <span class="affiliate-time">{{ formatTime(item.updated_at) }}</span>
            <ButtonStyled>
              <button @click="openEdit(item)"><EditIcon aria-hidden="true" /> 编辑</button>
            </ButtonStyled>
            <ButtonStyled color="red">
              <button @click="confirmRemove(item)"><TrashIcon aria-hidden="true" /> 移除</button>
            </ButtonStyled>
          </div>
        </li>
      </ul>
    </section>
  </div>
</template>

<script setup>
import { ref, computed } from "vue";
import { NewModal, ConfirmModal, ButtonStyled } from "@modrinth/ui";
import { PlusIcon, EditIcon, TrashIcon, LinkIcon } from "@modrinth/assets";
import Avatar from "~/components/ui/Avatar.vue";

const auth = await useAuth();

if (auth.value?.user?.role !== "admin") {
  throw createError({
    statusCode: 403,
    statusMessage: "权限不足",
    message: "只有超级管理员可以访问此页面",
  });
}

useHead({
  title: "联机合作方 - BBSMC",
  meta: [{ name: "robots", content: "noindex, nofollow" }],
});

const {
  data: items,
  pending,
  error,
  refresh,
} = await useAsyncData(
  "moderation-affiliates",
  () => useBaseFetch("affiliates", { internal: true }),
  {
    default: () => [],
  },
);

const keyword = ref("");
const filtered = computed(() => {
  const q = keyword.value.trim().toLowerCase();
  if (!q) return items.value;
  return items.value.filter((item) =>
    [item.project_name, item.slug, item.name, item.code, item.link].some(
      (value) => value && String(value).toLowerCase().includes(q),
    ),
  );
});

const editModal = ref(null);
const removeModal = ref(null);
const editing = ref(null);
const active = ref(null);
const lookedUp = ref(null);
const saving = ref(false);
const checking = ref(false);

const blankForm = () => ({ project: "", name: "", code: "", link: "" });
const form = ref(blankForm());

const notifySuccess = (text) =>
  addNotification({ group: "main", title: "成功", text, type: "success" });
const notifyError = (title, error, fallback) => {
  console.error(title, error);
  addNotification({
    group: "main",
    title,
    text: error?.data?.description || fallback || "操作失败，请重试",
    type: "error",
  });
};

const formatTime = (value) =>
  new Date(value).toLocaleString("zh-CN", { hour12: false, timeZone: "Asia/Shanghai" });

function openCreate() {
  editing.value = null;
  lookedUp.value = null;
  form.value = blankForm();
  editModal.value?.show();
}

function openEdit(item) {
  editing.value = item;
  lookedUp.value = null;
  form.value = {
    project: item.project_id,
    name: item.name,
    code: item.code ?? "",
    link: item.link,
  };
  editModal.value?.show();
}

async function lookupProject() {
  const key = form.value.project.trim();
  if (!key) return;
  checking.value = true;
  try {
    const project = await useBaseFetch(`project/${encodeURIComponent(key)}`);
    lookedUp.value = project;
    form.value.project = project.id;
    if (project.affiliate) {
      form.value.name = project.affiliate.name;
      form.value.code = project.affiliate.code ?? "";
      form.value.link = project.affiliate.link;
    }
  } catch (error) {
    lookedUp.value = null;
    notifyError("查询失败", error, "项目不存在或无法访问");
  } finally {
    checking.value = false;
  }
}

async function save() {
  const projectKey = form.value.project.trim();
  const affiliate = {
    name: form.value.name.trim(),
    code: form.value.code.trim() || null,
    link: form.value.link.trim(),
  };
  if (!projectKey || !affiliate.name || !affiliate.link) {
    notifyError("无法保存", null, "项目、合作方名称和购买链接为必填项");
    return;
  }
  saving.value = true;
  try {
    await useBaseFetch(`project/${encodeURIComponent(projectKey)}`, {
      method: "PATCH",
      body: { affiliate },
    });
    editModal.value?.hide();
    await refresh();
    notifySuccess(editing.value ? "已保存修改" : "已新增合作方");
  } catch (error) {
    notifyError("保存失败", error);
  } finally {
    saving.value = false;
  }
}

function confirmRemove(item) {
  active.value = item;
  removeModal.value?.show();
}

async function doRemove() {
  if (!active.value) return;
  try {
    await useBaseFetch(`project/${active.value.project_id}`, {
      method: "PATCH",
      body: { affiliate: null },
    });
    await refresh();
    notifySuccess("已移除合作方");
  } catch (error) {
    notifyError("移除失败", error);
  } finally {
    active.value = null;
  }
}
</script>

<style scoped lang="scss">
.header-section {
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  gap: var(--gap-md);
  margin-bottom: var(--gap-md);

  h2 {
    margin: 0;
  }

  .description {
    margin: var(--gap-xs) 0 0;
    color: var(--color-secondary);
  }
}

.toolbar {
  display: flex;
  align-items: center;
  gap: var(--gap-md);
  margin-bottom: var(--gap-md);

  .search-input {
    flex: 1;
    max-width: 24rem;
  }

  .count {
    color: var(--color-secondary);
    font-size: var(--font-size-sm);
  }
}

.state-text {
  padding: var(--gap-xl) 0;
  text-align: center;
  color: var(--color-secondary);
}

.affiliate-list {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: var(--gap-sm);
}

.affiliate-item {
  display: flex;
  align-items: center;
  gap: var(--gap-md);
  padding: var(--gap-md);
  border: 1px solid var(--color-divider);
  border-radius: var(--radius-lg);
  background: var(--color-bg);
}

.affiliate-info {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: var(--gap-xs);
}

.affiliate-title-row {
  display: flex;
  align-items: baseline;
  gap: var(--gap-sm);
  min-width: 0;

  .affiliate-project {
    font-weight: 700;
    color: var(--color-contrast);
  }

  .affiliate-slug {
    color: var(--color-secondary);
    font-size: var(--font-size-sm);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
}

.affiliate-meta {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: var(--gap-sm);
  font-size: var(--font-size-sm);

  .affiliate-code {
    padding: 0 var(--gap-xs);
    border-radius: var(--radius-sm);
    background: var(--color-button-bg);
    color: var(--color-secondary);
  }

  .affiliate-link {
    display: inline-flex;
    align-items: center;
    gap: var(--gap-xs);
    max-width: 28rem;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--color-link);

    svg {
      flex-shrink: 0;
    }
  }
}

.affiliate-actions {
  display: flex;
  align-items: center;
  gap: var(--gap-sm);
  flex-shrink: 0;

  .affiliate-time {
    color: var(--color-secondary);
    font-size: var(--font-size-sm);
  }
}

.affiliate-form {
  display: flex;
  flex-direction: column;
  gap: var(--gap-md);
  min-width: min(32rem, 90vw);

  .form-group {
    display: flex;
    flex-direction: column;
    gap: var(--gap-xs);

    label {
      font-weight: 600;
    }

    .required {
      color: var(--color-red);
    }

    .hint {
      color: var(--color-secondary);
    }
  }

  .inline-input {
    display: flex;
    gap: var(--gap-sm);

    input {
      flex: 1;
    }
  }
}

.modal-actions {
  display: flex;
  justify-content: flex-end;
  gap: var(--gap-sm);
  margin-top: var(--gap-lg);
}

@media (max-width: 900px) {
  .affiliate-item {
    flex-wrap: wrap;
  }

  .affiliate-actions {
    width: 100%;
    justify-content: flex-end;
  }
}
</style>
